//! Durable Issue, pull-request and comment attachments.

use crate::blob_storage::{BlobKey, BlobStorage};
use crate::deletion_recovery::{left_for_recovery, row_deletion, RowDeletion};
use crate::error::{invalid_request, not_found};
use crate::storage_work::StorageWork;
use anyhow::{Context, Result};
use chrono::Utc;
use rg_db::entities::attachment::{ActiveModel, Entity as AttachmentRow, Model as Attachment};
use rg_db::ops::comment_kind::CommentKind;
use sea_orm::{ActiveValue::Set, DatabaseConnection};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use tokio::io::AsyncReadExt;
use uuid::Uuid;

pub const MAX_ATTACHMENT_SIZE: usize = 100 * 1024 * 1024;
pub const DEFAULT_REPO_ATTACHMENT_QUOTA: i64 = 1024 * 1024 * 1024;

/// Files are stored as `attachments/<repository>/<uuid>/<filename>`.
const ATTACHMENTS: &str = "attachments";

const ALLOWED_EXTENSIONS: &[&str] = &[
    "avif",
    "cpuprofile",
    "csv",
    "dmp",
    "docx",
    "fodg",
    "fodp",
    "fods",
    "fodt",
    "gif",
    "gz",
    "jpeg",
    "jpg",
    "json",
    "jsonc",
    "log",
    "md",
    "mov",
    "mp4",
    "odf",
    "odg",
    "odp",
    "ods",
    "odt",
    "patch",
    "pdf",
    "png",
    "pptx",
    "svg",
    "tgz",
    "txt",
    "webm",
    "webp",
    "xls",
    "xlsx",
    "zip",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttachmentTarget {
    Issue(i64),
    PullRequest(i64),
    IssueComment(i64),
    ReviewComment(i64),
}

impl AttachmentTarget {
    pub fn matches(self, attachment: &Attachment) -> bool {
        match self {
            Self::Issue(id) => attachment.issue_id == Some(id),
            Self::PullRequest(id) => attachment.pull_request_id == Some(id),
            Self::IssueComment(id) => attachment.issue_comment_id == Some(id),
            Self::ReviewComment(id) => attachment.review_comment_id == Some(id),
        }
    }
}

// Wide by design: mirrors the attachment column set (repo/uploader identity + blob metadata).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn create_attachment(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    uploader_id: i64,
    target: AttachmentTarget,
    filename: &str,
    content_type: &str,
    data: &[u8],
) -> Result<Attachment> {
    create_attachment_from_source(
        db,
        storage,
        repo_id,
        uploader_id,
        target,
        filename,
        content_type,
        AttachmentSource::Buffered(data),
        data.len() as u64,
        &crate::storage_quota::StorageLimits::default(),
    )
    .await
}

/// Persist an attachment from a bounded temporary file without buffering the
/// complete upload in application memory.
#[allow(clippy::too_many_arguments)]
pub async fn create_attachment_from_file(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    uploader_id: i64,
    target: AttachmentTarget,
    filename: &str,
    content_type: &str,
    source: &Path,
    size: u64,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<Attachment> {
    let actual_size = tokio::fs::metadata(source)
        .await
        .with_context(|| format!("failed to inspect attachment upload {}", source.display()))?
        .len();
    if actual_size != size {
        anyhow::bail!("attachment upload size changed before storage");
    }
    create_attachment_from_source(
        db,
        storage,
        repo_id,
        uploader_id,
        target,
        filename,
        content_type,
        AttachmentSource::File(source),
        size,
        limits,
    )
    .await
}

enum AttachmentSource<'a> {
    #[cfg(test)]
    Buffered(&'a [u8]),
    File(&'a Path),
}

impl AttachmentSource<'_> {
    async fn sha256(&self) -> Result<String> {
        match self {
            #[cfg(test)]
            Self::Buffered(data) => Ok(hex::encode(Sha256::digest(data))),
            // Stream the digest over the bounded temporary file instead of
            // buffering the whole upload in memory.
            Self::File(source) => hash_file(source)
                .await
                .context("failed to hash attachment upload"),
        }
    }

    async fn store(&self, storage: &dyn BlobStorage, key: &BlobKey) -> Result<()> {
        match self {
            #[cfg(test)]
            Self::Buffered(data) => storage.put(key, data).await?,
            Self::File(source) => storage.put_file(key, source).await?,
        };
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn create_attachment_from_source(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    uploader_id: i64,
    target: AttachmentTarget,
    filename: &str,
    content_type: &str,
    source: AttachmentSource<'_>,
    size: u64,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<Attachment> {
    let prepared = prepare_attachment(db, repo_id, filename, size, limits).await?;
    let sha256 = source.sha256().await?;
    crate::storage_work::recorded(async {
        let publication_id = Uuid::new_v4().simple().to_string();
        crate::deletion_recovery::open_attachment_creation(storage, &publication_id, &prepared.key)
            .await?;

        if let Err(error) = source.store(storage, &prepared.key).await {
            cleanup_uncommitted_attachment(storage, &prepared.key, &publication_id, "blob write")
                .await;
            return Err(error).context("failed to store attachment blob");
        }

        persist_attachment(
            db,
            storage,
            repo_id,
            uploader_id,
            target,
            prepared,
            content_type,
            Some(sha256),
            &publication_id,
            limits,
        )
        .await
    })
    .await
}

/// Compute the hex-encoded SHA-256 of a file by streaming it in bounded chunks,
/// so a 100 MiB upload is never held in application memory just to be hashed.
async fn hash_file(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let read = file.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

struct PreparedAttachment {
    filename: String,
    uuid: String,
    key: BlobKey,
    size: i64,
}

async fn prepare_attachment(
    db: &DatabaseConnection,
    repo_id: i64,
    filename: &str,
    size: u64,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<PreparedAttachment> {
    let filename = validate_filename(filename)?;
    if size == 0 {
        return Err(invalid_request("attachment cannot be empty"));
    }
    if size > MAX_ATTACHMENT_SIZE as u64 {
        return Err(invalid_request("attachment exceeds the 100 MiB file limit"));
    }
    let size = i64::try_from(size)
        .map_err(|_| invalid_request("attachment exceeds the 100 MiB file limit"))?;
    let current_size = rg_db::ops::attachment_ops::repo_size(db, repo_id).await?;
    if current_size.saturating_add(size) > DEFAULT_REPO_ATTACHMENT_QUOTA {
        return Err(invalid_request("repository attachment quota exceeded"));
    }
    // The repository's shared budget across every store, when one is set.
    crate::storage_quota::check_room(db, repo_id, size as u64, limits)
        .await
        .map_err(crate::storage_quota::QuotaError::into_service_error)?;

    let uuid = Uuid::new_v4().to_string();
    let repo_segment = repo_id.to_string();
    let key = BlobKey::from_segments([
        ATTACHMENTS,
        repo_segment.as_str(),
        uuid.as_str(),
        filename.as_str(),
    ])?;
    Ok(PreparedAttachment {
        filename,
        uuid,
        key,
        size,
    })
}

#[allow(clippy::too_many_arguments)]
async fn persist_attachment(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    uploader_id: i64,
    target: AttachmentTarget,
    prepared: PreparedAttachment,
    content_type: &str,
    sha256: Option<String>,
    publication_id: &str,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<Attachment> {
    let PreparedAttachment {
        filename,
        uuid,
        key,
        size,
    } = prepared;

    let (issue_id, pull_request_id, issue_comment_id, review_comment_id) = match target {
        AttachmentTarget::Issue(id) => (Some(id), None, None, None),
        AttachmentTarget::PullRequest(id) => (None, Some(id), None, None),
        AttachmentTarget::IssueComment(id) => (None, None, Some(id), None),
        AttachmentTarget::ReviewComment(id) => (None, None, None, Some(id)),
    };
    let model = ActiveModel {
        uuid: Set(uuid),
        repo_id: Set(repo_id),
        uploader_id: Set(Some(uploader_id)),
        issue_id: Set(issue_id),
        pull_request_id: Set(pull_request_id),
        issue_comment_id: Set(issue_comment_id),
        review_comment_id: Set(review_comment_id),
        filename: Set(filename),
        blob_key: Set(key.to_string()),
        content_type: Set(normalize_content_type(content_type)),
        size: Set(size),
        download_count: Set(0),
        created_at: Set(Utc::now()),
        sha256: Set(sha256),
        ..Default::default()
    };
    match rg_db::ops::attachment_ops::create(db, model).await {
        Ok(attachment) => {
            if let Some(refusal) = over_quota_after_commit(db, &attachment, limits).await {
                // Row first, blob second: a row that outlives its blob is an
                // attachment that answers 404, a blob that outlives its row is
                // an orphan the open journal entry still names. If the row
                // cannot be removed the attachment stands, whole, past the
                // line — the honest answer is then that it was stored.
                let deleted = rg_db::ops::attachment_ops::delete_by_id(db, attachment.id).await;
                match row_deletion::<AttachmentRow>(db, attachment.id, deleted).await {
                    RowDeletion::Deleted(_) => {
                        cleanup_uncommitted_attachment(
                            storage,
                            &key,
                            publication_id,
                            "post-commit quota recheck",
                        )
                        .await;
                        return Err(refusal);
                    }
                    // The entry stays open, and recovery asks for the row.
                    RowDeletion::Undecided(error) => return Err(error),
                    RowDeletion::Refused(error) => tracing::warn!(
                        attachment_id = attachment.id,
                        repo_id,
                        error = %format!("{error:#}"),
                        refusal = %format!("{refusal:#}"),
                        "an attachment that committed past its repository's quota could not be \
                         rolled back; it stays stored"
                    ),
                }
            }
            if let Err(error) =
                crate::deletion_recovery::mark_committed(storage, publication_id).await
            {
                tracing::warn!(
                    attachment_id = attachment.id,
                    blob_key = %key,
                    repo_id,
                    error = %format!("{error:#}"),
                    "attachment publication committed, but its recovery entry could not be \
                     marked committed"
                );
            }
            crate::deletion_recovery::close(storage, publication_id).await;
            Ok(attachment)
        }
        Err(error) => {
            if !left_for_recovery(&error, "attachment", publication_id) {
                cleanup_uncommitted_attachment(storage, &key, publication_id, "metadata insert")
                    .await;
            }
            Err(error).context("failed to persist attachment metadata")
        }
    }
}

/// Whether `attachment`, now committed, put its repository past a quota that
/// the check before the upload let it through: two uploads checked at the
/// same moment both see room that only one of them fits in.
///
/// Only the attachments up to and including this one count against it, so
/// of two that both committed past the line the earlier keeps its place and
/// the later one is the one refused — never both. A recheck that cannot read
/// the sums keeps the attachment: it passed the check that could, and the
/// race this guards is the exception, not the rule.
async fn over_quota_after_commit(
    db: &DatabaseConnection,
    attachment: &Attachment,
    limits: &crate::storage_quota::StorageLimits,
) -> Option<anyhow::Error> {
    let recheck = async {
        let through =
            rg_db::ops::attachment_ops::repo_size_through(db, attachment.repo_id, attachment.id)
                .await?;
        if through > DEFAULT_REPO_ATTACHMENT_QUOTA {
            return Ok(Some(invalid_request(
                "repository attachment quota exceeded",
            )));
        }
        let Some(limit) = limits.repo_quota_bytes else {
            return Ok(None);
        };
        let usage = crate::storage_quota::usage(db, attachment.repo_id).await?;
        let others = usage.total_bytes().saturating_sub(usage.attachment_bytes);
        let mine = u64::try_from(through - attachment.size).unwrap_or(0);
        Ok::<_, anyhow::Error>(
            crate::storage_quota::exceeds(
                others.saturating_add(mine),
                u64::try_from(attachment.size).unwrap_or(0),
                limit,
            )
            .map(|exceeded| crate::error::payload_too_large(exceeded.message)),
        )
    };
    match recheck.await {
        Ok(refusal) => refusal,
        Err(error) => {
            tracing::warn!(
                attachment_id = attachment.id,
                repo_id = attachment.repo_id,
                error = %format!("{error:#}"),
                "could not recheck the quota after an attachment committed; keeping it"
            );
            None
        }
    }
}

/// Finish the graceful failure path without weakening the crash path.
///
/// The original write/DB error remains the request outcome. A successful
/// delete proves there is no orphan and lets us close the journal; a failed
/// delete keeps the durable entry for recovery to try again.
async fn cleanup_uncommitted_attachment(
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
            "attachment publication failed and cleanup could not prove the blob absent; the \
             recovery entry remains"
        ),
    }
}

pub async fn list_attachments(
    db: &DatabaseConnection,
    repo_id: i64,
    target: AttachmentTarget,
) -> Result<Vec<Attachment>> {
    match target {
        AttachmentTarget::Issue(id) => {
            rg_db::ops::attachment_ops::list_by_issue(db, repo_id, id).await
        }
        AttachmentTarget::PullRequest(id) => {
            rg_db::ops::attachment_ops::list_by_pull_request(db, repo_id, id).await
        }
        AttachmentTarget::IssueComment(id) => {
            rg_db::ops::attachment_ops::list_by_issue_comment(db, repo_id, id).await
        }
        AttachmentTarget::ReviewComment(id) => {
            rg_db::ops::attachment_ops::list_by_review_comment(db, repo_id, id).await
        }
    }
}

/// The attachments of the comments `comment_ids`, by comment: one query for a
/// page of them, however many comments it has.
///
/// An agent run is given none. It reads what people with write access wrote,
/// and has no tool to fetch a file with.
pub async fn attachments_of_comments(
    db: &DatabaseConnection,
    repo_id: i64,
    kind: CommentKind,
    comment_ids: &[i64],
) -> Result<HashMap<i64, Vec<Attachment>>> {
    let mut by_comment: HashMap<i64, Vec<Attachment>> = HashMap::new();
    if crate::agent::trust::reading_for_a_run() {
        return Ok(by_comment);
    }
    for (comment, attachment) in
        rg_db::ops::attachment_ops::list_by_comments(db, repo_id, kind, comment_ids).await?
    {
        by_comment.entry(comment).or_default().push(attachment);
    }
    Ok(by_comment)
}

pub async fn get_attachment(
    db: &DatabaseConnection,
    repo_id: i64,
    target: AttachmentTarget,
    attachment_id: i64,
) -> Result<Attachment> {
    // Typed, not a message: the handlers used to sniff `"not found"` out of the
    // rendered string, which quietly answers 404 to any other error whose text
    // happens to contain those words.
    let attachment = rg_db::ops::attachment_ops::find_by_id(db, attachment_id)
        .await?
        .ok_or_else(|| not_found("attachment"))?;
    if attachment.repo_id != repo_id || !target.matches(&attachment) {
        return Err(not_found("attachment"));
    }
    Ok(attachment)
}

// There is deliberately no `download_attachment` here. An in-memory download
// service existed for a while — it read the whole blob, verified its sha256 and
// bumped the download counter — but nothing ever called it: the HTTP layer
// streams the file from disk (`api::attachments::stream_attachment`) precisely
// so a 100 MiB attachment is never buffered. That left the integrity check on a
// branch no request could reach, and a second copy of the counter increment free
// to drift away from the live one. The check now runs on the streaming path,
// where the bytes actually are.

/// Delete an attachment: its row first, its file only once the row is known to
/// be gone.
///
/// A deleted file cannot be brought back when the row stays after all, and no
/// copy of it can be relied on for that, because writing it back can fail too.
/// So nothing touches the file before the database has answered. The journal
/// names it from before the row goes, as it does for an upload. Whatever
/// interrupts this, recovery asks for the row, and deletes the file when there
/// is none.
pub async fn delete_attachment(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_id: i64,
    target: AttachmentTarget,
    attachment_id: i64,
) -> Result<()> {
    let attachment = get_attachment(db, repo_id, target, attachment_id).await?;
    let key = BlobKey::new(attachment.blob_key)?;
    crate::storage_work::recorded(async {
        let entry = Uuid::new_v4().simple().to_string();
        crate::deletion_recovery::open_attachment_creation(storage, &entry, &key).await?;
        let deleted = rg_db::ops::attachment_ops::delete_by_id(db, attachment.id).await;
        let deleted = match row_deletion::<AttachmentRow>(db, attachment.id, deleted).await {
            RowDeletion::Deleted(deleted) => deleted,
            RowDeletion::Refused(error) => {
                crate::deletion_recovery::close(storage, &entry).await;
                return Err(error).context("failed to delete attachment metadata");
            }
            // The entry stays open, and recovery asks for the row.
            RowDeletion::Undecided(error) => return Err(error),
        };
        match storage.delete(&key).await {
            Ok(_) => crate::deletion_recovery::close(storage, &entry).await,
            Err(error) => tracing::warn!(
                attachment_id,
                repo_id,
                blob_key = %key,
                %error,
                "the file of a deleted attachment could not be deleted; recovery tries again"
            ),
        }
        // The scope lookup and the delete are separate, so a concurrent request can
        // take the row in between. That one owns the deletion, and this one must not
        // answer 204 for it.
        if deleted {
            Ok(())
        } else {
            Err(not_found("attachment"))
        }
    })
    .await
}

/// Attachments that go together with the thread they hang on.
///
/// Their rows go in the transaction that decides whether the thread goes at all,
/// and their files only after it: a deletion that is refused takes nothing. Each
/// file is in the recovery journal from before the transaction, so if the server
/// stops between the two, recovery finds no row for the file and deletes it.
pub(crate) struct Removal<'a> {
    storage: &'a dyn BlobStorage,
    /// The journal entry of each file by its key.
    declared: std::collections::HashMap<String, String>,
    /// Keeps recovery from these entries until this is dropped.
    work: StorageWork,
}

impl<'a> Removal<'a> {
    /// Declare that `these` attachments are about to go. Dropped without an
    /// answer, as when the transaction fails, it leaves the question to recovery.
    pub(crate) async fn declare(
        db: &DatabaseConnection,
        storage: &'a dyn BlobStorage,
        these: Vec<sea_orm::sea_query::SimpleExpr>,
    ) -> Result<Self> {
        let mut removal = Self {
            storage,
            declared: Default::default(),
            work: StorageWork::begin(),
        };
        for key in rg_db::ops::attachment_ops::blob_keys(db, these).await? {
            let entry = Uuid::new_v4().simple().to_string();
            let blob = BlobKey::new(key.clone())?;
            removal
                .work
                .scope(crate::deletion_recovery::open_attachment_creation(
                    storage, &entry, &blob,
                ))
                .await?;
            removal.declared.insert(key, entry);
        }
        Ok(removal)
    }

    /// The thread stays, and so do its attachments.
    pub(crate) async fn withdraw(self) {
        for entry in self.declared.values() {
            crate::deletion_recovery::close(self.storage, entry).await;
        }
    }

    /// The thread is gone with the rows of the attachments: delete their files.
    pub(crate) async fn finish(mut self, blob_keys: Vec<String>) {
        for key in blob_keys {
            let entry = self.declared.remove(&key);
            let deleted = match BlobKey::new(key.clone()) {
                Ok(blob) => self.work.scope(self.storage.delete(&blob)).await,
                Err(error) => Err(error),
            };
            match (deleted, entry) {
                (Ok(_), Some(entry)) => {
                    crate::deletion_recovery::close(self.storage, &entry).await;
                }
                (Ok(_), None) => {}
                (Err(error), entry) => tracing::warn!(
                    blob_key = %key,
                    %error,
                    recovery_tries_again = entry.is_some(),
                    "the file of a deleted attachment could not be deleted"
                ),
            }
        }
        // Whoever deleted the rest in the meantime takes care of their files.
        self.withdraw().await;
    }
}

/// What became of the copies [`settle_deletion_copies`] found.
#[derive(Default)]
pub(crate) struct SettledCopies {
    /// Back in the place of the file their attachment had lost.
    pub(crate) restored: usize,
    /// Left as they are, because the database did not say what they are for.
    pub(crate) failed: usize,
}

/// Settle the copies that v0.4.6 and older made of a file before they deleted
/// it, and then its row. A server that stopped in between left the copy, and it
/// is all there is of the file when the row stayed. Every other copy is
/// deleted, `older_than` being how long ago an old server may still have been
/// working with it.
pub(crate) async fn settle_deletion_copies(
    db: &DatabaseConnection,
    repo_root: &Path,
    older_than: std::time::Duration,
) -> SettledCopies {
    let mut settled = SettledCopies::default();
    let root = repo_root.join(ATTACHMENTS);
    let copies = tokio::task::spawn_blocking(move || deletion_copies(&root, older_than)).await;
    for copy in copies.unwrap_or_default() {
        match settle_deletion_copy(db, repo_root, &copy).await {
            Ok(restored) => settled.restored += usize::from(restored),
            Err(error) => {
                tracing::warn!(
                    path = %copy.path.display(),
                    error = %format!("{error:#}"),
                    "could not settle the copy that an interrupted deletion of an attachment left; \
                     it stays there for the next start"
                );
                settled.failed += 1;
            }
        }
    }
    settled
}

/// Whether the copy went back to its attachment.
async fn settle_deletion_copy(
    db: &DatabaseConnection,
    repo_root: &Path,
    copy: &DeletionCopy,
) -> Result<bool> {
    let row = rg_db::ops::attachment_ops::find_decided(db, copy.repo_id, &copy.uuid).await?;
    if let Some(attachment) = row {
        let file = repo_root.join(BlobKey::new(attachment.blob_key)?.as_str());
        if !tokio::fs::try_exists(&file).await? {
            tokio::fs::rename(&copy.path, &file).await?;
            tracing::warn!(
                attachment_id = attachment.id,
                repo_id = copy.repo_id,
                path = %file.display(),
                "put back the file of an attachment whose deletion an older version did not finish"
            );
            return Ok(true);
        }
    }
    crate::platform::fs::discard_file_async("attachment blob backup", &copy.path).await;
    Ok(false)
}

struct DeletionCopy {
    path: std::path::PathBuf,
    repo_id: i64,
    uuid: String,
}

/// The copies under `attachments/<repository>/<uuid>/`, untouched for
/// `older_than`.
fn deletion_copies(root: &Path, older_than: std::time::Duration) -> Vec<DeletionCopy> {
    let named = |of: &Path| -> Vec<(String, std::fs::DirEntry)> {
        std::fs::read_dir(of)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry)))
            .collect()
    };
    let mut copies = Vec::new();
    for (repository, directory) in named(root) {
        let Ok(repo_id) = repository.parse::<i64>() else {
            continue;
        };
        for (uuid, directory) in named(&directory.path()) {
            for (name, entry) in named(&directory.path()) {
                let is_over = || {
                    let metadata = entry.metadata().ok()?;
                    let age = metadata.modified().ok()?.elapsed().unwrap_or_default();
                    Some(metadata.is_file() && age >= older_than)
                };
                if crate::staging::is_attachment_deletion_copy(&name) && is_over() == Some(true) {
                    copies.push(DeletionCopy {
                        path: entry.path(),
                        repo_id,
                        uuid: uuid.clone(),
                    });
                }
            }
        }
    }
    copies
}

/// Every rejection here is the uploader's to fix, so each one is typed as such:
/// the handler classifies on [`InvalidRequest`] rather than on "the service
/// returned an error", which is what used to make an unwritable blob store look
/// like a bad filename.
fn validate_filename(filename: &str) -> Result<String> {
    let filename = filename.trim();
    // The path half of the rule is shared with release assets: both keep the
    // uploader's name and both join it onto a directory on the way back out.
    crate::platform::path::validate_upload_filename("attachment", filename)?;
    let extension = filename
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    if !ALLOWED_EXTENSIONS.contains(&extension.as_str()) {
        return Err(invalid_request("attachment file type is not allowed"));
    }
    Ok(filename.to_string())
}

fn normalize_content_type(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value.len() > 255 || value.contains(['\r', '\n']) {
        "application/octet-stream".to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        create_attachment, create_attachment_from_file, delete_attachment, normalize_content_type,
        over_quota_after_commit, validate_filename, AttachmentTarget, Removal,
        DEFAULT_REPO_ATTACHMENT_QUOTA,
    };
    use crate::blob_storage::{
        BlobKey, BlobMetadata, BlobStorage, BlobStorageError, LocalBlobStorage,
    };
    use crate::error::InvalidRequest;
    use futures::future::BoxFuture;
    use sea_orm::{ActiveValue::Set, ConnectOptions, ConnectionTrait, Database};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::SystemTime;

    /// A real local backend whose disk can be full for attachments, and whose
    /// server can stop while it deletes one.
    struct FaultyLocalStorage {
        inner: LocalBlobStorage,
        full: AtomicBool,
        stop_at_delete: Option<Stop>,
        stopped: tokio::sync::Notify,
    }

    #[derive(Clone, Copy, Debug)]
    enum Stop {
        BeforeTheBytesGo,
        AfterTheBytesWent,
    }

    impl FaultyLocalStorage {
        fn new(root: &std::path::Path) -> Self {
            Self {
                inner: LocalBlobStorage::new(root),
                full: AtomicBool::new(false),
                stop_at_delete: None,
                stopped: tokio::sync::Notify::new(),
            }
        }

        fn check_space(&self, key: &BlobKey) -> crate::blob_storage::Result<()> {
            if !is_attachment(key) || !self.full.load(Ordering::SeqCst) {
                return Ok(());
            }
            Err(BlobStorageError::io(
                "attachment",
                std::path::PathBuf::from(key.as_str()),
                std::io::Error::other("injected failure: no space left"),
            ))
        }
    }

    impl BlobStorage for FaultyLocalStorage {
        fn backend_name(&self) -> &'static str {
            self.inner.backend_name()
        }

        fn put<'a>(
            &'a self,
            key: &'a BlobKey,
            data: &'a [u8],
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            Box::pin(async move {
                self.check_space(key)?;
                self.inner.put(key, data).await
            })
        }

        fn put_file<'a>(
            &'a self,
            key: &'a BlobKey,
            source: &'a std::path::Path,
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            Box::pin(async move {
                self.check_space(key)?;
                self.inner.put_file(key, source).await
            })
        }

        fn get<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<Vec<u8>>> {
            self.inner.get(key)
        }

        fn metadata<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            self.inner.metadata(key)
        }

        fn exists<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<bool>> {
            self.inner.exists(key)
        }

        fn delete<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<bool>> {
            Box::pin(async move {
                match self.stop_at_delete.filter(|_| is_attachment(key)) {
                    None => return self.inner.delete(key).await,
                    Some(Stop::BeforeTheBytesGo) => {}
                    Some(Stop::AfterTheBytesWent) => {
                        self.inner.delete(key).await?;
                    }
                }
                self.stopped.notify_one();
                std::future::pending().await
            })
        }

        fn list<'a>(
            &'a self,
            prefix: Option<&'a BlobKey>,
        ) -> BoxFuture<'a, crate::blob_storage::Result<Vec<BlobMetadata>>> {
            self.inner.list(prefix)
        }

        fn local_path(&self, key: &BlobKey) -> Option<std::path::PathBuf> {
            self.inner.local_path(key)
        }
    }

    fn is_attachment(key: &BlobKey) -> bool {
        key.as_str().starts_with("attachments/")
    }

    fn directory_names(directory: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .expect("read the blob directory")
            .map(|entry| {
                entry
                    .expect("a blob directory entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[derive(Default)]
    struct MemoryBlobStorage {
        objects: Mutex<BTreeMap<BlobKey, Vec<u8>>>,
        operations: Mutex<Vec<String>>,
    }

    impl MemoryBlobStorage {
        fn record(&self, operation: &str, key: &BlobKey) {
            self.operations
                .lock()
                .unwrap()
                .push(format!("{operation}:{key}"));
        }

        fn take_operations(&self) -> Vec<String> {
            std::mem::take(&mut *self.operations.lock().unwrap())
        }

        fn injected_error(&self, what: &str, key: &BlobKey) -> BlobStorageError {
            BlobStorageError::io(
                what,
                std::path::PathBuf::from(format!("<injected>/{key}")),
                std::io::Error::other("injected blob storage failure"),
            )
        }

        fn metadata_for(&self, key: BlobKey, len: usize) -> BlobMetadata {
            BlobMetadata {
                key,
                size: len as u64,
                modified: Some(SystemTime::UNIX_EPOCH),
            }
        }
    }

    impl BlobStorage for MemoryBlobStorage {
        fn backend_name(&self) -> &'static str {
            "memory-test"
        }

        fn put<'a>(
            &'a self,
            key: &'a BlobKey,
            data: &'a [u8],
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            Box::pin(async move {
                self.record("put", key);
                self.objects
                    .lock()
                    .unwrap()
                    .insert(key.clone(), data.to_vec());
                Ok(self.metadata_for(key.clone(), data.len()))
            })
        }

        fn put_file<'a>(
            &'a self,
            key: &'a BlobKey,
            source: &'a std::path::Path,
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            Box::pin(async move {
                self.record("put_file", key);
                let data = tokio::fs::read(source)
                    .await
                    .map_err(|_error| self.injected_error("attachment restore file read", key))?;
                self.put(key, &data).await
            })
        }

        fn get<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<Vec<u8>>> {
            Box::pin(async move {
                self.objects
                    .lock()
                    .unwrap()
                    .get(key)
                    .cloned()
                    .ok_or_else(|| BlobStorageError::NotFound(key.clone()))
            })
        }

        fn metadata<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            Box::pin(async move {
                let len = self
                    .objects
                    .lock()
                    .unwrap()
                    .get(key)
                    .map(Vec::len)
                    .ok_or_else(|| BlobStorageError::NotFound(key.clone()))?;
                Ok(self.metadata_for(key.clone(), len))
            })
        }

        fn exists<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<bool>> {
            Box::pin(async move { Ok(self.objects.lock().unwrap().contains_key(key)) })
        }

        fn delete<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<bool>> {
            Box::pin(async move {
                self.record("delete", key);
                Ok(self.objects.lock().unwrap().remove(key).is_some())
            })
        }

        fn list<'a>(
            &'a self,
            prefix: Option<&'a BlobKey>,
        ) -> BoxFuture<'a, crate::blob_storage::Result<Vec<BlobMetadata>>> {
            Box::pin(async move {
                let objects = self.objects.lock().unwrap();
                Ok(objects
                    .iter()
                    .filter(|(key, _)| {
                        prefix
                            .map(|prefix| key.as_str().starts_with(prefix.as_str()))
                            .unwrap_or(true)
                    })
                    .map(|(key, data)| self.metadata_for(key.clone(), data.len()))
                    .collect())
            })
        }
    }

    #[test]
    fn validates_gitea_default_extensions() {
        assert_eq!(validate_filename("trace.JSON").unwrap(), "trace.JSON");
        assert!(validate_filename("payload.exe").is_err());
        assert!(validate_filename("../report.pdf").is_err());
    }

    #[test]
    fn sanitizes_content_type_headers() {
        assert_eq!(normalize_content_type(""), "application/octet-stream");
        assert_eq!(
            normalize_content_type("text/plain\r\nx: y"),
            "application/octet-stream"
        );
    }

    async fn setup_db() -> sea_orm::DatabaseConnection {
        let mut opt = ConnectOptions::new("sqlite::memory:");
        opt.max_connections(1);
        let db = Database::connect(opt).await.unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        db
    }

    async fn seed_issue_attachment(
        db: &sea_orm::DatabaseConnection,
        storage: &dyn BlobStorage,
    ) -> rg_db::entities::attachment::Model {
        let now = chrono::Utc::now();
        let user = rg_db::ops::user_ops::create(
            db,
            rg_db::entities::user::ActiveModel {
                username: Set("attachment_loss".to_string()),
                email: Set("attachment_loss@example.test".to_string()),
                password_hash: Set(String::new()),
                is_admin: Set(false),
                is_active: Set(true),
                auth_provider: Set("local".to_string()),
                mfa_enabled: Set(false),
                login_attempts: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let repo = rg_db::ops::repo_ops::create(
            db,
            rg_db::entities::repository::ActiveModel {
                owner_id: Set(user.id),
                name: Set("attachment-loss".to_string()),
                is_private: Set(false),
                default_branch: Set("main".to_string()),
                stars_count: Set(0),
                forks_count: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let issue = sea_orm::ActiveModelTrait::insert(
            rg_db::entities::issue::ActiveModel {
                repo_id: Set(repo.id),
                number: Set(1),
                title: Set("attachment loss".to_string()),
                body: Set(None),
                state: Set("open".to_string()),
                author_id: Set(user.id),
                assignee_id: Set(None),
                milestone_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                closed_at: Set(None),
                deleted_at: Set(None),
                ..Default::default()
            },
            db,
        )
        .await
        .unwrap();

        create_attachment(
            db,
            storage,
            repo.id,
            user.id,
            AttachmentTarget::Issue(issue.id),
            "evidence.txt",
            "text/plain",
            b"attachment body",
        )
        .await
        .unwrap()
    }

    /// A row as a concurrent upload would have left it, `size` bytes large.
    async fn insert_competitor(
        db: &sea_orm::DatabaseConnection,
        beside: &rg_db::entities::attachment::Model,
        name: &str,
        size: i64,
    ) -> rg_db::entities::attachment::Model {
        rg_db::ops::attachment_ops::create(
            db,
            rg_db::entities::attachment::ActiveModel {
                uuid: Set(uuid::Uuid::new_v4().to_string()),
                repo_id: Set(beside.repo_id),
                uploader_id: Set(beside.uploader_id),
                issue_id: Set(beside.issue_id),
                filename: Set(name.to_string()),
                blob_key: Set(format!("attachments/{}/{name}", beside.repo_id)),
                content_type: Set("text/plain".to_string()),
                size: Set(size),
                download_count: Set(0),
                created_at: Set(chrono::Utc::now()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    /// Two uploads that both committed past the line: only the later one —
    /// the one whose prefix holds the other — is over it. Before, a recheck
    /// over the whole repository found both over and refused both.
    #[tokio::test]
    async fn of_two_attachments_past_the_quota_only_the_later_is_over() {
        let db = setup_db().await;
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::LocalBlobStorage::new(dir.path().to_path_buf());
        let seeded = seed_issue_attachment(&db, &storage).await;
        let unlimited = crate::storage_quota::StorageLimits::default();

        let half = DEFAULT_REPO_ATTACHMENT_QUOTA / 2;
        let earlier = insert_competitor(&db, &seeded, "earlier.bin", half).await;
        let later = insert_competitor(&db, &seeded, "later.bin", half).await;
        assert!(over_quota_after_commit(&db, &earlier, &unlimited)
            .await
            .is_none());
        let refusal = over_quota_after_commit(&db, &later, &unlimited)
            .await
            .expect("the later upload is the one past the attachment quota");
        assert!(
            refusal.downcast_ref::<InvalidRequest>().is_some(),
            "{refusal:#}"
        );

        // The same rule under the repository budget, which answers 413.
        for row in [&earlier, &later] {
            rg_db::ops::attachment_ops::delete_by_id(&db, row.id)
                .await
                .unwrap();
        }
        let budget = crate::storage_quota::StorageLimits {
            repo_quota_bytes: Some(u64::try_from(seeded.size).unwrap() + 1000),
            ..Default::default()
        };
        let earlier = insert_competitor(&db, &seeded, "earlier.bin", 600).await;
        let later = insert_competitor(&db, &seeded, "later.bin", 600).await;
        assert!(over_quota_after_commit(&db, &earlier, &budget)
            .await
            .is_none());
        let refusal = over_quota_after_commit(&db, &later, &budget)
            .await
            .expect("the later upload is the one past the budget");
        assert!(
            refusal
                .downcast_ref::<crate::error::PayloadTooLarge>()
                .is_some(),
            "{refusal:#}"
        );
    }

    /// The race end to end: a competitor commits between this upload's check
    /// and its row. The upload is refused, its row is gone, and so is its blob;
    /// and when the row cannot be removed the attachment stands whole — the
    /// blob is never deleted from under a row that still names it.
    #[tokio::test]
    async fn an_attachment_that_loses_the_quota_race_is_rolled_back_row_first() {
        let db = setup_db().await;
        let dir = tempfile::tempdir().unwrap();
        let storage = crate::blob_storage::LocalBlobStorage::new(dir.path().to_path_buf());
        let seeded = seed_issue_attachment(&db, &storage).await;
        let room = DEFAULT_REPO_ATTACHMENT_QUOTA - seeded.size;
        db.execute_unprepared(&format!(
            "CREATE TRIGGER quota_race BEFORE INSERT ON attachments \
             WHEN NEW.filename IN ('late.txt', 'kept.txt') BEGIN \
             INSERT INTO attachments(uuid, repo_id, uploader_id, issue_id, filename, blob_key, \
             content_type, size, download_count, created_at) VALUES (lower(hex(randomblob(16))), \
             NEW.repo_id, NEW.uploader_id, NEW.issue_id, 'competitor.txt', \
             'attachments/competitor', 'text/plain', {}, 0, NEW.created_at); END;",
            room - 4
        ))
        .await
        .unwrap();
        let upload = |name: &'static str| {
            create_attachment(
                &db,
                &storage,
                seeded.repo_id,
                seeded.uploader_id.unwrap(),
                AttachmentTarget::Issue(seeded.issue_id.unwrap()),
                name,
                "text/plain",
                b"ten bytes!",
            )
        };
        let named = |name: &'static str| {
            let db = db.clone();
            async move {
                rg_db::ops::attachment_ops::list_by_issue(
                    &db,
                    seeded.repo_id,
                    seeded.issue_id.unwrap(),
                )
                .await
                .unwrap()
                .into_iter()
                .filter(|row| row.filename == name)
                .collect::<Vec<_>>()
            }
        };
        fn count_named(root: &std::path::Path, name: &str) -> usize {
            std::fs::read_dir(root)
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .map(|entry| {
                            let path = entry.path();
                            if path.is_dir() {
                                count_named(&path, name)
                            } else {
                                usize::from(entry.file_name() == name)
                            }
                        })
                        .sum()
                })
                .unwrap_or(0)
        }
        let blobs_named = |name: &str| count_named(dir.path(), name);

        let refusal = upload("late.txt").await.expect_err("the late upload loses");
        assert!(
            refusal.downcast_ref::<InvalidRequest>().is_some(),
            "{refusal:#}"
        );
        assert!(
            named("late.txt").await.is_empty(),
            "the loser's row is gone"
        );
        assert_eq!(blobs_named("late.txt"), 0, "the loser's blob is gone");
        assert_eq!(named("competitor.txt").await.len(), 1, "the winner stays");

        // Row deletion broken: the attachment stays, blob and row together.
        for winner in named("competitor.txt").await {
            rg_db::ops::attachment_ops::delete_by_id(&db, winner.id)
                .await
                .unwrap();
        }
        db.execute_unprepared(
            "CREATE TRIGGER no_delete BEFORE DELETE ON attachments BEGIN \
             SELECT RAISE(ABORT, 'injected failure: DELETE on attachments'); END;",
        )
        .await
        .unwrap();
        let kept = upload("kept.txt")
            .await
            .expect("an attachment that cannot be rolled back is reported as stored");
        assert_eq!(named("kept.txt").await.len(), 1);
        assert_eq!(
            blobs_named("kept.txt"),
            1,
            "the blob must not be deleted while its row stands: {kept:?}"
        );
    }

    fn assert_journal_wraps_blob_write(
        operations: &[String],
        blob_key: &BlobKey,
        write_operation: &str,
    ) {
        let journal = operations
            .iter()
            .position(|event| event.starts_with("put:_deleted/journal/"))
            .expect("the recovery intent must be durable before publication");
        let blob = operations
            .iter()
            .position(|event| event == &format!("{write_operation}:{blob_key}"))
            .expect("the attachment blob write must be visible in the operation trace");
        let committed = operations
            .iter()
            .position(|event| event.starts_with("put:_deleted/committed/"))
            .expect("the successful metadata insert must be marked committed");
        assert!(
            journal < blob,
            "intent was not written before the blob: {operations:?}"
        );
        assert!(
            blob < committed,
            "the commit marker preceded the blob: {operations:?}"
        );
        assert!(
            operations
                .iter()
                .any(|event| event.starts_with("delete:_deleted/journal/")),
            "a completed publication left its journal entry: {operations:?}"
        );
    }

    #[tokio::test]
    async fn buffered_and_file_backed_uploads_share_the_same_recovery_boundary() {
        let db = setup_db().await;
        let storage = MemoryBlobStorage::default();
        let buffered = seed_issue_attachment(&db, &storage).await;
        let buffered_key = BlobKey::new(buffered.blob_key.clone()).unwrap();
        assert_journal_wraps_blob_write(&storage.take_operations(), &buffered_key, "put");

        let source_dir = tempfile::tempdir().unwrap();
        let source = source_dir.path().join("file-backed.txt");
        tokio::fs::write(&source, b"file-backed attachment")
            .await
            .unwrap();
        let file_backed = create_attachment_from_file(
            &db,
            &storage,
            buffered.repo_id,
            buffered.uploader_id.unwrap(),
            AttachmentTarget::Issue(buffered.issue_id.unwrap()),
            "file-backed.txt",
            "text/plain",
            &source,
            22,
            &crate::storage_quota::StorageLimits::default(),
        )
        .await
        .unwrap();
        let file_backed_key = BlobKey::new(file_backed.blob_key).unwrap();
        assert_journal_wraps_blob_write(&storage.take_operations(), &file_backed_key, "put_file");
    }

    /// The next start of a server that has the storage to itself. Afterwards no
    /// deletion is open any more, and the answer is whether the file is there.
    async fn start_again(
        db: &sea_orm::DatabaseConnection,
        root: &std::path::Path,
        key: &BlobKey,
        what: &str,
    ) -> bool {
        let report = crate::deletion_recovery::recover_interrupted_storage_at(
            db,
            root,
            std::time::Duration::ZERO,
        )
        .await;
        assert_eq!(report.failed, 0, "{what}: {report:?}");
        let storage = LocalBlobStorage::new(root);
        let open = crate::deletion_recovery::journalled_deletion_ids(&storage)
            .await
            .expect("read the journal");
        assert!(open.is_empty(), "{what}: the journal still holds {open:?}");
        storage.exists(key).await.expect("look for the file")
    }

    async fn row_is_there(db: &sea_orm::DatabaseConnection, id: i64) -> bool {
        rg_db::ops::attachment_ops::find_by_id(db, id)
            .await
            .unwrap()
            .is_some()
    }

    /// card_999fbe612788: the files are deleted after the commit, so a server may
    /// stop between the two. Whether they go is then up to the rows.
    #[tokio::test]
    async fn a_removal_nobody_finished_is_decided_by_the_rows() {
        let root = tempfile::tempdir().expect("blob root");
        let db = setup_db().await;
        let storage = LocalBlobStorage::new(root.path());
        let attachment = seed_issue_attachment(&db, &storage).await;
        let issue_id = attachment.issue_id.unwrap();
        let key = BlobKey::new(attachment.blob_key.clone()).unwrap();
        for deleted in [false, true] {
            let these = rg_db::ops::attachment_ops::in_issue(issue_id);
            let removal = Removal::declare(&db, &storage, these).await.unwrap();
            if deleted {
                let left = rg_db::ops::issue_ops::delete_with_attachments(
                    &db,
                    None,
                    attachment.repo_id,
                    issue_id,
                )
                .await
                .unwrap();
                assert_eq!(left, Some(vec![key.to_string()]));
            }
            assert!(storage.exists(&key).await.unwrap(), "{deleted}");
            drop(removal);

            crate::deletion_recovery::recover_interrupted_storage_at(
                &db,
                root.path(),
                std::time::Duration::ZERO,
            )
            .await;

            assert_eq!(storage.exists(&key).await.unwrap(), !deleted, "{deleted}");
        }
    }

    /// card_fb2695fd780d: the file of an attachment may go only once its row is
    /// known to be gone. The disk takes nothing here, so a file deleted too early
    /// is one that cannot be put back.
    #[tokio::test]
    async fn an_attachment_whose_deletion_failed_keeps_its_bytes() {
        const REFUSED: &str = "a refused deletion";
        const NOT_COMMITTED: &str = "a deletion that did not commit";
        const UNDECIDED: &str = "a deletion nobody knows the outcome of";
        for (what, row_stays) in [
            (REFUSED, true),
            (NOT_COMMITTED, true),
            (UNDECIDED, true),
            (UNDECIDED, false),
        ] {
            let root = tempfile::tempdir().expect("blob root");
            let db = setup_db().await;
            let storage = FaultyLocalStorage::new(root.path());
            let attachment = seed_issue_attachment(&db, &storage).await;
            let key = BlobKey::new(attachment.blob_key.clone()).unwrap();
            let fault = if what == REFUSED {
                "CREATE TRIGGER attachments_fault BEFORE DELETE ON attachments \
                 BEGIN SELECT RAISE(ABORT, 'injected failure: DELETE on attachments'); END;"
            } else {
                // The constraint is looked at by the `COMMIT`, which fails.
                "CREATE TABLE commit_outage_parent (id INTEGER PRIMARY KEY); \
                 CREATE TABLE commit_outage (parent_id INTEGER \
                     REFERENCES commit_outage_parent (id) DEFERRABLE INITIALLY DEFERRED); \
                 CREATE TRIGGER attachments_fault AFTER DELETE ON attachments \
                 BEGIN INSERT INTO commit_outage VALUES (1); END;"
            };
            db.execute_unprepared(fault).await.unwrap();
            if what == UNDECIDED {
                // `rg_db::read_decided` waits for other writers with this table.
                db.execute_unprepared("ALTER TABLE repositories RENAME TO out_of_reach")
                    .await
                    .unwrap();
            }
            storage.full.store(true, Ordering::SeqCst);

            delete_attachment(
                &db,
                &storage,
                attachment.repo_id,
                AttachmentTarget::Issue(attachment.issue_id.unwrap()),
                attachment.id,
            )
            .await
            .expect_err("the failure of the database must reach the caller");

            assert_eq!(
                directory_names(storage.local_path(&key).unwrap().parent().unwrap()),
                ["evidence.txt"],
                "{what} left something beside the file"
            );
            assert!(
                storage.exists(&key).await.unwrap(),
                "{what} took the last copy of the bytes"
            );
            if what == UNDECIDED {
                db.execute_unprepared("ALTER TABLE out_of_reach RENAME TO repositories")
                    .await
                    .unwrap();
            }
            db.execute_unprepared("DROP TRIGGER attachments_fault")
                .await
                .unwrap();
            if !row_stays {
                assert!(rg_db::ops::attachment_ops::delete_by_id(&db, attachment.id)
                    .await
                    .unwrap());
            }
            assert_eq!(row_is_there(&db, attachment.id).await, row_stays, "{what}");
            assert_eq!(
                start_again(&db, root.path(), &key, what).await,
                row_stays,
                "{what}: the bytes and the row do not agree"
            );
        }
    }

    /// The same for a server that stops in the middle of a deletion.
    #[tokio::test]
    async fn a_deletion_cut_short_leaves_no_row_without_its_bytes() {
        for stop in [Stop::BeforeTheBytesGo, Stop::AfterTheBytesWent] {
            let root = tempfile::tempdir().expect("blob root");
            let db = setup_db().await;
            let mut storage = FaultyLocalStorage::new(root.path());
            storage.stop_at_delete = Some(stop);
            let attachment = seed_issue_attachment(&db, &storage).await;
            let key = BlobKey::new(attachment.blob_key.clone()).unwrap();

            tokio::select! {
                answer = delete_attachment(
                    &db,
                    &storage,
                    attachment.repo_id,
                    AttachmentTarget::Issue(attachment.issue_id.unwrap()),
                    attachment.id,
                ) => panic!("the deletion was to stop, and answered {answer:?}"),
                () = storage.stopped.notified() => {}
            }

            let what = format!("{stop:?}");
            let bytes = start_again(&db, root.path(), &key, &what).await;
            assert_eq!(
                bytes,
                row_is_there(&db, attachment.id).await,
                "{what}: the bytes and the row do not agree"
            );
        }
    }

    /// v0.4.6 kept a copy of the file while it deleted the row. A stop left the
    /// copy, and between the two steps it was all that was left of a file whose
    /// row was still there.
    #[tokio::test]
    async fn the_copy_an_older_version_left_goes_back_to_a_row_that_misses_it() {
        for (row, file) in [(true, false), (true, true), (false, false)] {
            let what = format!("row {row}, file {file}");
            let root = tempfile::tempdir().expect("blob root");
            let db = setup_db().await;
            let storage = LocalBlobStorage::new(root.path());
            let attachment = seed_issue_attachment(&db, &storage).await;
            let key = BlobKey::new(attachment.blob_key.clone()).unwrap();
            let path = storage.local_path(&key).expect("a file-backed blob");
            let copy =
                path.with_file_name(format!(".attachment-backup-{}.tmp", uuid::Uuid::new_v4()));
            std::fs::copy(&path, &copy).unwrap();
            if !file {
                std::fs::remove_file(&path).unwrap();
            }
            if !row {
                assert!(rg_db::ops::attachment_ops::delete_by_id(&db, attachment.id)
                    .await
                    .unwrap());
            }

            assert_eq!(
                start_again(&db, root.path(), &key, &what).await,
                row,
                "{what}: the bytes and the row do not agree"
            );
            assert!(!copy.exists(), "{what}: the copy is still there");
        }
    }
}
