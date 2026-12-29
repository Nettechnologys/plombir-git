//! What a storage mutation started, and who finishes the ones a killed process left.
//!
//! Every cross-store deletion in this tree runs the same three steps, in the
//! same order, for the same reason: move the bytes out of the live namespace
//! with a rename, delete the metadata, and only then destroy the tombstone.
//! Deleting the bytes first is not compensable — a metadata failure after a
//! successful unlink leaves a live row advertising a download whose bytes are
//! gone for good — so the rename is what makes the whole thing reversible.
//!
//! It is reversible *by the process that made it*. `SIGKILL`, the OOM killer
//! and a container restart run no compensation, exactly as they run no
//! destructors, and what they leave behind is not a leaked scratch file:
//!
//! - killed **before** the metadata commit, the row is still live and still
//!   points at the live name, while the bytes sit beside it under a private
//!   one. Every read answers `404` or `500` for a file that is physically
//!   there, and nothing ever comes back for it.
//! - killed **after** the metadata commit, no row names the bytes at all. They
//!   are invisible to retention (which walks rows) and to the operator (who has
//!   no reason to look), and the space is gone until the volume fills up.
//!
//! [`crate::staging`] is the same arc for in-flight upload spools, and the
//! difference is what this module exists for: a spool holds a draft nobody has
//! accepted, so the sweep there can simply delete what it finds. A tombstone
//! holds *live bytes that may still belong to a live row*. Deleting one is
//! destroying production data, and putting one back on top of a name something
//! else has since taken is destroying it the other way round. So the pass here
//! cannot decide from the filesystem alone — it needs to know whether the
//! metadata delete this tombstone belongs to actually committed.
//!
//! That bit lives in a journal entry the deletion writes *before* it moves
//! anything, and a commit marker it writes *after* the metadata is gone. Both
//! are ordinary objects in the same [`BlobStorage`] the instance already has,
//! which is why this needs no migration: the recovery pass reads the journal,
//! asks whether the marker is there, and knows which of the two outcomes above
//! it is looking at.
//!
//! Not every operation that moves live bytes aside is a deletion. A repository
//! transfer performs the same three steps for the same reason — move the bytes,
//! change the metadata, clean up — but its two outcomes are not the deletion's
//! two outcomes: once the row names the new owner, the bytes belong exactly
//! where the move already put them, and destroying them would destroy a live
//! repository. So a journal entry carries a [`Disposition`]: what the *marker*
//! means. The uncommitted branch is shared, because "the metadata never
//! changed, so put the bytes back where it still looks" is the same sentence
//! for both.
//!
//! The direction of the residual risk is deliberate. A journal entry with no
//! marker is *restored*, never destroyed — so an entry whose marker write was
//! itself interrupted costs space (bytes back in a live namespace no row names,
//! which is the ordinary orphan class) rather than data. Destroying anything
//! requires positive evidence that the metadata is gone.
//!
//! For a repository that ordinary orphan is not ordinary. Its directory is
//! `<namespace>/<name>.git`, so bytes put back for a row that is gone hold a
//! name nobody can take again (F49). Its entry therefore carries the
//! repository's id, and without a marker the row is asked: a live one gets its
//! bytes back, and for one that is gone they stay aside as a tombstone. They are
//! kept and not destroyed because an absent row is weaker evidence than a
//! marker — a database restored from a backup, or the wrong one, reads the same
//! — and `plombir-git list-tombstones` shows them to somebody who can tell.
//!
//! A transfer or a rename asks the same row a different question: which of the
//! two addresses does it have now. The answer is where the bytes belong, marker
//! or not (F48). Such a move also holds a lease in the database, under the id of
//! its journal entry, and the pass releases the ones whose move is over: a lease
//! left behind refuses the next move and the deletion for hours (F72).
//!
//! Deleting an account or an organization is a series of repository deletions
//! under one claim on its row, and the claim is all that a dead run leaves of
//! it between two of them. The pass ends with those: each is finished, or, when
//! it may not be, the namespace is opened again (F41). Who asked for it is kept
//! beside the journal ([`crate::deletion_request`]).
//!
//! All of these hold an [`operation_lock`] from before their first journal entry
//! or claim to after their last one, and the pass touches nothing it could not
//! take that lock for. A free lock means that the operation is over however
//! young its entry is, and a held one that it is not however old. That is what
//! lets a running server repeat the pass every minute ([`RecoveryWatch`]).
//!
//! Everything else in the journal is one request's own: an upload, the creation
//! of a repository, the deletion of a release or an artifact. Its entry names the
//! server that runs it instead, whose lock file says whether it lives, and a
//! server knows of its own requests which are still at work
//! ([`crate::storage_work`]). So these are settled every minute as well, and
//! none of them for being old: an upload may take as long as it takes
//! (card_dce72e707736).
//!
//! What an older version left claims neither, and nor does the work of a server
//! that could not lock its file. That is judged by age, and only at a start.
//!
//! A free lock says nothing about the database, though. It can still be carrying
//! out the last `COMMIT` of a process that is gone, or of one that lost its
//! connection, and an ordinary read answers with the row from before it. So the
//! row is read by [`rg_db::read_decided`], which waits for the outcome, wherever
//! bytes or keys follow from what it says. Without an answer nothing moves.
//!
//! An operation that fails and puts its bytes back closes its entry only when
//! all of them are back. Otherwise the entry stays, and so does the lease of a
//! move, until a pass or the next operation on that repository settles it. No
//! operation begins on a repository whose entry is still there, and no deletion
//! of a release, an artifact, a cache or a package version whose last one is
//! ([`open_row_deletion`], card_75fc14888eb1).
//!
//! A request that lives on and only lost the answer to its `COMMIT` is in the same
//! place. The error says so ([`rg_db::CommitOutcomeUnknown`]), and whoever gets it
//! takes no bytes away and puts none back: a deletion asks for its row
//! ([`row_deletion`]), and a publication leaves its entry to the next pass
//! ([`left_for_recovery`]).
//!
//! Repository and attachment creation are the inverse operations. They publish
//! a final path or blob before they can insert the row, so an interrupted create
//! leaves bytes to discard rather than bytes to restore. A marker alone cannot
//! make that decision safely: the process can die after the row commits but
//! before the marker write. Creation entries therefore carry the database key,
//! and the pass keeps the bytes whenever that live row exists. Only a successful
//! database read proving the row absent authorises removal, and it waits for
//! whoever may still be inserting that row ([`rg_db::find_decided`]).
//!
//! A repository path needs one more read. Blob keys and cache paths are private
//! to the request that wrote them, but `<namespace>/<name>.git` is spelled from
//! names that change hands, so an old entry can point at a repository created
//! long after it. The path itself is therefore looked up as well, and a live
//! repository there — whoever owns it — keeps its directory. One that is only
//! being created there has no row yet, so its own entry speaks for it.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::blob_storage::{BlobKey, BlobStorage, LocalBlobStorage};
use crate::deletion_request;
use crate::operation_lock::{self, OperationLock, Subject};
use crate::storage_work::{self, StorageWork};
use rg_db::entities::repository::Entity as Repository;
use sea_orm::{EntityTrait, PrimaryKeyTrait};

/// How long an operation must have gone unfinished before the pass at start acts
/// on it, when nothing says whether it is still running: it holds no
/// [`operation_lock`], and its entry names no server. An older version leaves
/// such entries, and so does a server that could not lock its own file.
///
/// The pass runs before this process serves anything, so an operation of its
/// own can never be caught by it. The bound is for the case it cannot rule out:
/// a second process — a rolling restart with an overlap window, or a second
/// container pointed at the same storage root — with an operation genuinely in
/// flight. An hour is far above what one of these takes and far below the
/// "forever" that a tombstone gets otherwise.
///
/// Where a second process is ruled out — a file-backed SQLite server holds a
/// lease every other one is refused by — the server passes zero instead, and
/// nothing waits for a later start.
pub const INTERRUPTED_DELETION_AGE: Duration = Duration::from_secs(60 * 60);

/// The first key segment every deletion staging namespace already shares.
///
/// Shared with [`crate::deletion_inventory`], which walks the same tree for the
/// tombstones this journal never recorded: the one name for the staging area
/// has to be the one name, or the report and the pass would be reading two
/// different directories that happen to be spelled alike.
pub(crate) const DELETED: &str = "_deleted";
/// Where a deletion records what it is about to move.
pub(crate) const JOURNAL: &str = "journal";
/// Where a deletion records that its metadata delete committed.
pub(crate) const COMMITTED: &str = "committed";

/// The journal entry of one deletion.
pub(crate) fn journal_key(deletion_id: &str) -> anyhow::Result<BlobKey> {
    Ok(BlobKey::from_segments([
        DELETED,
        JOURNAL,
        validated_id(deletion_id)?,
    ])?)
}

/// The commit marker of one deletion.
fn committed_key(deletion_id: &str) -> anyhow::Result<BlobKey> {
    Ok(BlobKey::from_segments([
        DELETED,
        COMMITTED,
        validated_id(deletion_id)?,
    ])?)
}

/// Refuse a deletion id that is not the shape every producer builds.
///
/// Every call site spells its id `Uuid::new_v4().simple()`, and this is what
/// keeps that true: the id becomes a key segment, and a segment assembled from
/// anything user-controlled is how a private namespace stops being private.
/// `from_segments` would percent-encode a stray separator rather than let it
/// through, so this is not the only guard — it is the one that fails loudly
/// instead of silently storing a journal entry under a name the recovery pass
/// would then read back as a different id.
fn validated_id(deletion_id: &str) -> anyhow::Result<&str> {
    let plausible = !deletion_id.is_empty()
        && deletion_id.len() <= 64
        && deletion_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    anyhow::ensure!(
        plausible,
        "deletion id {deletion_id:?} is not a plausible identifier for a deletion journal entry"
    );
    Ok(deletion_id)
}

/// One representation a deletion moved out of the live namespace.
///
/// The two variants are the two stores a deletion in this tree ever touches: a
/// [`BlobStorage`] prefix moved with [`BlobStorage::move_prefix`], and a path
/// renamed beside itself because it predates the blob store or belongs to a
/// tree no `BlobKey` names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StagedBytes {
    /// A blob-storage prefix: `live` is where the surviving metadata looks.
    BlobPrefix { live: String, staged: String },
    /// A filesystem path — a file or a whole directory.
    Path { live: String, staged: String },
    /// A final repository path claimed before its row was inserted.
    RepositoryCreation {
        path: String,
        owner_id: i64,
        org_id: Option<i64>,
        name: String,
        /// The keys under which a fork stores copies of its source's LFS
        /// objects, see [`record_lfs_copies`]. They go before the directory
        /// does: it is what keeps the name, and these keys with it, from
        /// everybody else.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        lfs_objects: Vec<String>,
    },
    /// A final attachment blob published before its metadata row was inserted.
    AttachmentCreation { blob_key: String },
    /// A final CI artifact blob published before its metadata row was inserted.
    ArtifactCreation { blob_key: String },
    /// A final CI cache archive published before its metadata row was upserted.
    CacheCreation { path: String, repo_id: i64 },
    /// A final package blob published before its package-file row was inserted.
    PackageFileCreation { blob_key: String },
    /// The file of a release, stored before the row `asset_id` was inserted.
    ReleaseAssetCreation { blob_key: String, asset_id: i64 },
}

impl StagedBytes {
    /// A prefix a deletion is about to move within the blob store.
    pub fn blob_prefix(live: &BlobKey, staged: &BlobKey) -> Self {
        Self::BlobPrefix {
            live: live.to_string(),
            staged: staged.to_string(),
        }
    }

    /// A path a deletion is about to rename beside itself.
    ///
    /// A path the platform cannot spell as UTF-8 is refused rather than
    /// lossily encoded: the journal is what a later process renames *back*, and
    /// a lossy round-trip would point that rename at a path that is not the one
    /// the bytes came from.
    pub fn path(live: &Path, staged: &Path) -> anyhow::Result<Self> {
        let spell = |path: &Path| -> anyhow::Result<String> {
            path.to_str().map(str::to_owned).ok_or_else(|| {
                anyhow::anyhow!(
                    "path {} cannot be recorded in a deletion journal entry because it is not \
                     valid UTF-8",
                    path.display()
                )
            })
        };
        Ok(Self::Path {
            live: spell(live)?,
            staged: spell(staged)?,
        })
    }

    fn repository_creation(
        path: &Path,
        owner_id: i64,
        org_id: Option<i64>,
        name: &str,
    ) -> anyhow::Result<Self> {
        let path = path.to_str().map(str::to_owned).ok_or_else(|| {
            anyhow::anyhow!(
                "repository path {} cannot be recorded in a recovery journal entry because it \
                 is not valid UTF-8",
                path.display()
            )
        })?;
        Ok(Self::RepositoryCreation {
            path,
            owner_id,
            org_id,
            name: name.to_string(),
            lfs_objects: Vec::new(),
        })
    }

    /// The path a repository creation claims. Unlike every other name in the
    /// journal, somebody else can want the same one.
    fn claimed_path(&self) -> Option<&str> {
        match self {
            Self::RepositoryCreation { path, .. } => Some(path),
            _ => None,
        }
    }

    fn attachment_creation(blob_key: &BlobKey) -> Self {
        Self::AttachmentCreation {
            blob_key: blob_key.to_string(),
        }
    }

    fn artifact_creation(blob_key: &BlobKey) -> Self {
        Self::ArtifactCreation {
            blob_key: blob_key.to_string(),
        }
    }

    fn cache_creation(path: &Path, repo_id: i64) -> anyhow::Result<Self> {
        let path = path.to_str().map(str::to_owned).ok_or_else(|| {
            anyhow::anyhow!(
                "CI cache archive path {} cannot be recorded in a recovery journal entry because \
                 it is not valid UTF-8",
                path.display()
            )
        })?;
        Ok(Self::CacheCreation { path, repo_id })
    }

    fn package_file_creation(blob_key: &BlobKey) -> Self {
        Self::PackageFileCreation {
            blob_key: blob_key.to_string(),
        }
    }
}

/// What the commit marker of one journal entry authorizes.
///
/// The uncommitted outcome is the same for every producer — the metadata never
/// changed, so the bytes go back to the name it still looks at. This is the
/// other outcome. A missing marker says neither by itself: see [`decide`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    /// A deletion: no row names the staged bytes any more, so destroy them.
    ///
    /// The default because it is what every entry written before this field
    /// existed meant, and an entry from such a build must keep meaning it.
    #[default]
    Destroy,
    /// A move: the committed metadata names the staged location, so the bytes
    /// are already where they belong and the pass only forgets the entry.
    Keep,
    /// A create: keep the final path iff its database row exists.
    RepositoryCreation,
    /// An attachment upload: keep the final blob iff its database row exists.
    AttachmentCreation,
    /// A CI artifact upload: keep the final blob iff its database row exists.
    ArtifactCreation,
    /// A CI cache upload: keep the final archive iff its database row names it.
    CacheCreation,
    /// A package upload: keep the final blob iff its package-file row names it.
    PackageFileCreation,
    /// The upload of a release file: keep it iff its database row exists.
    ReleaseAssetCreation,
}

/// What one deletion declared it was about to move, before it moved it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeletionJournalEntry {
    /// The id every staged name of this deletion is built from.
    pub(crate) deletion_id: String,
    /// What was being deleted, in the words the recovery log line uses.
    pub(crate) what: String,
    /// When the deletion declared itself — the age bound reads this rather than
    /// the object's mtime, so a storage backend that rewrites timestamps cannot
    /// make an interrupted deletion look fresh forever.
    pub(crate) staged_at: DateTime<Utc>,
    /// Every representation, in the order it is moved. Recovery restores them
    /// in reverse, the way each producer's own compensation does.
    pub(crate) staged: Vec<StagedBytes>,
    /// What a commit marker on this entry authorizes. Defaulted rather than
    /// required so an entry a previous build left behind is still readable, and
    /// reads as the deletion it was.
    #[serde(default)]
    pub(crate) disposition: Disposition,
    /// The repository whose own storage this entry is about, when it is about
    /// one. Absent for everything else, and from the entries of a build that
    /// did not record it — see [`DeletionJournalEntry::deleted_repository`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) repo_id: Option<i64>,
    /// Whether the operation holds the [`crate::operation_lock`] of its
    /// repository until this entry is gone. Not so in an entry of an older
    /// version, and there a free lock does not mean that nobody is at work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) locked: bool,
    /// The server whose request this is, when it keeps count of it
    /// ([`crate::storage_work`]) and others can see whether it runs
    /// ([`crate::lease::announce_server`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) server: Option<i64>,
    /// The row whose deletion took these bytes aside. Without a marker it says
    /// whether they go back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) row: Option<DeletedRow>,
}

/// The row a deletion of something smaller than a repository is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletedRow {
    Release(i64),
    ReleaseAsset(i64),
    PackageVersion(i64),
    Artifact(i64),
    /// The row of a cache outlives its archive: the next publication under the
    /// same key takes it over. So it is told by the archive it names.
    CacheArchive {
        repo_id: i64,
        path: String,
    },
}

impl DeletedRow {
    /// Whether the row is still there, once every change to it is decided.
    async fn is_there(&self, db: &rg_db::DatabaseConnection) -> anyhow::Result<bool> {
        use rg_db::entities::{artifact, package_version, release, release_asset};
        use rg_db::read_decided;
        Ok(match self {
            Self::Release(id) => read_decided::<release::Entity>(db, *id).await?.is_some(),
            Self::ReleaseAsset(id) => read_decided::<release_asset::Entity>(db, *id)
                .await?
                .is_some(),
            Self::PackageVersion(id) => read_decided::<package_version::Entity>(db, *id)
                .await?
                .is_some(),
            Self::Artifact(id) => read_decided::<artifact::Entity>(db, *id).await?.is_some(),
            Self::CacheArchive { repo_id, path } => {
                rg_db::ops::ci_retention_ops::exists_by_file_path(db, *repo_id, path).await?
            }
        })
    }
}

/// What an entry of a repository deletion says it was.
const REPOSITORY: &str = "repository";

impl DeletionJournalEntry {
    /// The repository whose lock this entry is settled under: the one it deletes
    /// or moves, or whose name the bytes it is about are stored under.
    fn repository(&self) -> Option<i64> {
        match self.disposition {
            Disposition::Destroy if self.row.is_some() => self.repo_id,
            Disposition::Destroy => self.deleted_repository(),
            Disposition::Keep => self.repo_id,
            Disposition::RepositoryCreation
            | Disposition::AttachmentCreation
            | Disposition::ArtifactCreation
            | Disposition::CacheCreation => None,
            Disposition::PackageFileCreation | Disposition::ReleaseAssetCreation => self.repo_id,
        }
    }

    /// The mirror whose clone is among what this entry moves, by its repository.
    fn mirror_clone(&self) -> Option<i64> {
        self.staged.iter().find_map(|representation| {
            let StagedBytes::Path { live, .. } = representation else {
                return None;
            };
            // A repository may be called `8.mirror`, and have a directory of that
            // name among its own.
            crate::mirror::service::repository_of_clone(Path::new(live))
                .filter(|id| self.repo_id.is_none_or(|repo_id| repo_id == *id))
        })
    }

    /// The repository this entry deletes, if it deletes one.
    ///
    /// An entry from before the id was recorded still spells it: the directory
    /// of a repository being deleted is staged as
    /// `<name>.git.deleted-<repo id>-<deletion id>`.
    fn deleted_repository(&self) -> Option<i64> {
        if self.disposition != Disposition::Destroy || self.row.is_some() {
            return None;
        }
        if self.repo_id.is_some() || self.what != REPOSITORY {
            return self.repo_id;
        }
        self.staged.iter().find_map(|representation| {
            let StagedBytes::Path { live, staged } = representation else {
                return None;
            };
            if !live.ends_with(".git") {
                return None;
            }
            let file_name = Path::new(staged).file_name()?.to_str()?;
            let (_, repo_id, _) = crate::deletion_inventory::staged_sibling(file_name)?;
            repo_id?.parse().ok()
        })
    }
}

/// Declare what a deletion is about to move, before it moves it.
///
/// Ordering is the whole point: an entry written after the first rename would
/// leave exactly the window this module exists to close. A failure here is
/// therefore a failed deletion, not a warning — refusing to move bytes we
/// cannot record is the same rule as refusing to delete metadata whose bytes
/// we could not stage.
pub async fn open(
    storage: &dyn BlobStorage,
    deletion_id: &str,
    what: &str,
    staged: Vec<StagedBytes>,
) -> anyhow::Result<()> {
    declare(
        storage,
        deletion_id,
        what,
        staged,
        Disposition::Destroy,
        None,
        None,
    )
    .await
}

/// Declare what the deletion of `row` is about to move, unless an earlier one
/// left bytes of the same row aside.
///
/// That one failed and could not put them back, or its server died. Were this one
/// to go on, it would find nothing at the live names, delete the row, and leave
/// bytes that no row names. So it settles the earlier one first, and is refused
/// as a conflict when that cannot be done yet, or when somebody else is deleting
/// the row at this moment.
///
/// Its own entry goes first: of two that begin together, at least one sees the
/// other.
///
/// `repo_id` is the repository whose name the bytes are stored under, and the
/// caller holds its lock ([`crate::operation_lock::share`]). Should they have to
/// go back later, that happens before the repository is moved. `None` when a
/// move does not touch them.
pub async fn open_row_deletion(
    storage: &dyn BlobStorage,
    db: &rg_db::DatabaseConnection,
    deletion_id: &str,
    what: &str,
    repo_id: Option<i64>,
    row: DeletedRow,
    staged: Vec<StagedBytes>,
) -> anyhow::Result<()> {
    declare(
        storage,
        deletion_id,
        what,
        staged,
        Disposition::Destroy,
        repo_id,
        Some(row.clone()),
    )
    .await?;
    let settled = settle_deletions_before(storage, db, Some(deletion_id), &row).await;
    if settled.is_err() {
        close(storage, deletion_id).await;
    }
    settled
}

/// Settle what earlier deletions of `row` left aside, or refuse as a conflict.
///
/// For a deletion that has to look for the bytes before it can declare what it is
/// about to move ([`open_row_deletion`]).
pub async fn settle_row_deletions(
    storage: &dyn BlobStorage,
    db: &rg_db::DatabaseConnection,
    row: &DeletedRow,
) -> anyhow::Result<()> {
    settle_deletions_before(storage, db, None, row).await
}

/// Settle every deletion of `row` in the journal but `except`.
async fn settle_deletions_before(
    storage: &dyn BlobStorage,
    db: &rg_db::DatabaseConnection,
    except: Option<&str>,
    row: &DeletedRow,
) -> anyhow::Result<()> {
    for earlier in journalled_deletion_ids(storage).await? {
        if except == Some(earlier.as_str()) {
            continue;
        }
        let key = journal_key(&earlier)?;
        let entry = match read_entry_if_there(storage, &key).await {
            Ok(Some(entry)) if entry.row.as_ref() == Some(row) => entry,
            Ok(_) => continue,
            // Whose it is cannot be told, and one bad entry must not stop every
            // deletion on the instance. The pass reports it.
            Err(error) => {
                tracing::debug!(earlier, error = %format!("{error:#}"), "skipped an unreadable journal entry");
                continue;
            }
        };
        let hold = match (entry.server, crate::lease::this_server()) {
            (Some(server), Some(this)) => ask_about(&this.repo_root, &entry, server).await,
            // Without file locks a single server may run there, and this is it.
            (None, None) => Work::claim(&entry),
            _ => Work::Unknown,
        };
        let Work::Over(hold) = hold else {
            return Err(deletion_unfinished());
        };
        // Read again: whoever was at work until now may have settled it.
        let Some(entry) = read_entry_if_there(storage, &key).await? else {
            continue;
        };
        let ended = hold
            .scope(settle_entry(storage, Some(db), &earlier, &entry))
            .await;
        if !ended.is_over {
            return Err(deletion_unfinished());
        }
    }
    Ok(())
}

fn deletion_unfinished() -> anyhow::Error {
    crate::error::conflict(
        "an earlier deletion of this is not finished; try again in a minute, and if that does not \
         help, the server log says what it is waiting for",
    )
}

/// Declare what the deletion of a repository is about to move.
///
/// [`open`] for the one deletion whose bytes hold a name other people can want:
/// with the id recorded, a pass that finds no commit marker asks whether the
/// row is still there instead of assuming it is.
pub async fn open_repository_deletion(
    storage: &dyn BlobStorage,
    deletion_id: &str,
    repo_id: i64,
    staged: Vec<StagedBytes>,
) -> anyhow::Result<()> {
    declare(
        storage,
        deletion_id,
        REPOSITORY,
        staged,
        Disposition::Destroy,
        Some(repo_id),
        None,
    )
    .await
}

/// Declare what the transfer or rename of a repository is about to relocate.
///
/// Same ordering rule and same failure rule as [`open`]; the difference is what
/// the bytes are owed afterwards. A move's committed outcome is "the row now
/// names the destination", so the recovery pass has to leave the bytes at the
/// destination rather than destroy them as it would a tombstone.
///
/// `live` in every [`StagedBytes`] is the *source* name and `staged` is the
/// destination. The first one has to be the Git directory: its two paths are the
/// two addresses, and a pass that finds no commit marker compares them with the
/// one the row of `repo_id` has.
///
/// `move_id` is the token of the transfer lease the move holds. That is what
/// lets the pass tell a lease whose move is still recorded here from one that
/// nobody holds any more.
pub async fn open_repository_move(
    storage: &dyn BlobStorage,
    move_id: &str,
    repo_id: i64,
    staged: Vec<StagedBytes>,
) -> anyhow::Result<()> {
    declare(
        storage,
        move_id,
        "repository transfer",
        staged,
        Disposition::Keep,
        Some(repo_id),
        None,
    )
    .await
}

/// Declare a repository path immediately before a create or fork claims it.
///
/// Unlike a deletion or move, recovery must consult the database: a missing
/// marker can mean either "the process died before the insert" or "the insert
/// committed and the process died before writing the marker". The namespace
/// tuple is the same unique identity used by the create path itself; it
/// identifies this create, not the path, whose names may belong to another
/// account by the time the entry is read — recovery asks about both.
pub async fn open_repository_creation(
    storage: &dyn BlobStorage,
    creation_id: &str,
    what: &str,
    path: &Path,
    owner_id: i64,
    org_id: Option<i64>,
    name: &str,
) -> anyhow::Result<()> {
    let creation = StagedBytes::repository_creation(path, owner_id, org_id, name)?;
    // Until the row is there, this is what tells a pass over an older entry that
    // the directory is not that one's.
    let is_taken = storage_work::current()
        .is_some_and(|work| creation.claimed_path().is_some_and(|path| !work.take(path)));
    if is_taken {
        return Err(crate::error::conflict(
            "a repository is being created at this address right now; try again in a moment",
        ));
    }
    declare(
        storage,
        creation_id,
        what,
        vec![creation],
        Disposition::RepositoryCreation,
        None,
        None,
    )
    .await
}

/// Add to the entry of a fork the keys it is about to copy its source's LFS
/// objects to. The rows of these objects come with the row of the fork, so a
/// copy that was made for nothing is found by this entry or by nobody.
///
/// Before the first copy, like every entry: one that cannot be recorded is not
/// made.
pub(crate) async fn record_lfs_copies(
    storage: &dyn BlobStorage,
    creation_id: &str,
    keys: &[BlobKey],
) -> anyhow::Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut entry = read_entry_if_there(storage, &journal_key(creation_id)?)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the recovery entry of repository {creation_id} is gone"))?;
    let [StagedBytes::RepositoryCreation { lfs_objects, .. }] = entry.staged.as_mut_slice() else {
        anyhow::bail!("recovery entry {creation_id} is not of a repository creation");
    };
    lfs_objects.extend(keys.iter().map(ToString::to_string));
    write_entry(storage, &entry).await
}

/// Declare a final attachment blob immediately before publishing it.
///
/// Like repository creation, recovery cannot decide from a commit marker
/// alone: the process can die after the attachment row commits but before the
/// marker write. The exact blob key is therefore recorded so recovery can ask
/// the indexed metadata column before deleting anything.
pub async fn open_attachment_creation(
    storage: &dyn BlobStorage,
    creation_id: &str,
    blob_key: &BlobKey,
) -> anyhow::Result<()> {
    declare(
        storage,
        creation_id,
        "attachment publication",
        vec![StagedBytes::attachment_creation(blob_key)],
        Disposition::AttachmentCreation,
        None,
        None,
    )
    .await
}

/// Declare a final CI artifact blob immediately before publishing it.
///
/// A missing marker is not proof that the artifact insert failed: the process
/// can die after that insert commits. Recovery records the exact request-private
/// key and asks the database before it removes any bytes.
pub async fn open_artifact_creation(
    storage: &dyn BlobStorage,
    creation_id: &str,
    blob_key: &BlobKey,
) -> anyhow::Result<()> {
    declare(
        storage,
        creation_id,
        "CI artifact publication",
        vec![StagedBytes::artifact_creation(blob_key)],
        Disposition::ArtifactCreation,
        None,
        None,
    )
    .await
}

/// Declare a final CI cache archive immediately before publishing it.
///
/// Cache rows are mutable: the ownership proof is the exact `(repo_id,
/// file_path)` pair, not merely the cache key whose row a later publication may
/// already have replaced. Recovery may remove this request-private path only
/// after that exact lookup succeeds and says no.
pub async fn open_cache_creation(
    storage: &dyn BlobStorage,
    publication_id: &str,
    repo_id: i64,
    path: &Path,
) -> anyhow::Result<()> {
    declare(
        storage,
        publication_id,
        "CI cache publication",
        vec![StagedBytes::cache_creation(path, repo_id)?],
        Disposition::CacheCreation,
        None,
        None,
    )
    .await
}

/// Declare a final package blob immediately before publishing it.
///
/// Package object keys are request-private, so the exact `package_file.storage_path`
/// is the ownership boundary. Recovery may delete the blob only after the
/// database successfully proves that no row names this key.
///
/// The key begins with the name of the repository, whose lock a publish holds.
/// A move of it settles this entry first, as it does that of the file of a
/// release ([`open_release_asset_creation`]).
pub async fn open_package_file_creation(
    storage: &dyn BlobStorage,
    publication_id: &str,
    blob_key: &BlobKey,
) -> anyhow::Result<()> {
    declare(
        storage,
        publication_id,
        "package file publication",
        vec![StagedBytes::package_file_creation(blob_key)],
        Disposition::PackageFileCreation,
        operation_lock::held_repository(),
        None,
    )
    .await
}

/// Declare the file of a release immediately before storing it.
///
/// Its key is built from the id its row is going to have, which nobody else is
/// ever given (`release_ops::reserve_asset_id`). So the row with that id says
/// whether the file stays.
///
/// The key begins with the name of repository `repo_id`, whose lock the caller
/// holds. A move of it settles this entry first, or the file would go along and
/// the entry name a place where nothing is. Where there are no file locks the
/// server that is at work answers for the entry, as for any other upload.
pub(crate) async fn open_release_asset_creation(
    storage: &dyn BlobStorage,
    publication_id: &str,
    repo_id: i64,
    asset_id: i64,
    blob_key: &BlobKey,
) -> anyhow::Result<()> {
    declare(
        storage,
        publication_id,
        "release asset publication",
        vec![StagedBytes::ReleaseAssetCreation {
            blob_key: blob_key.to_string(),
            asset_id,
        }],
        Disposition::ReleaseAssetCreation,
        operation_lock::is_held(Subject::Repository(repo_id)).then_some(repo_id),
        None,
    )
    .await
}

async fn declare(
    storage: &dyn BlobStorage,
    deletion_id: &str,
    what: &str,
    staged: Vec<StagedBytes>,
    disposition: Disposition,
    repo_id: Option<i64>,
    row: Option<DeletedRow>,
) -> anyhow::Result<()> {
    // Before the entry is there to be found. A repository's own is spoken for by
    // its lock. That of a row has to be told from other deletions, which share it.
    let counted = (repo_id.is_none() || row.is_some())
        && storage_work::current().is_some_and(|work| work.take(deletion_id));
    let entry = DeletionJournalEntry {
        deletion_id: deletion_id.to_string(),
        what: what.to_string(),
        staged_at: Utc::now(),
        staged,
        disposition,
        repo_id,
        locked: repo_id.is_some_and(|id| operation_lock::is_held(Subject::Repository(id))),
        server: crate::lease::this_server()
            .filter(|_| counted)
            .map(|server| server.number),
        row,
    };
    write_entry(storage, &entry).await
}

async fn write_entry(
    storage: &dyn BlobStorage,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(entry).map_err(|error| {
        anyhow::anyhow!("failed to serialize a deletion journal entry: {error}")
    })?;
    storage
        .put(&journal_key(&entry.deletion_id)?, &body)
        .await
        .map_err(|error| {
            anyhow::Error::new(error).context(format!(
                "failed to record the deletion journal entry of {} — its bytes were left in the \
                 live namespace rather than moved aside unrecorded",
                entry.what
            ))
        })?;
    Ok(())
}

/// Record that the metadata change committed.
///
/// This is what stops a later recovery pass from putting the bytes back: with
/// the marker in hand it destroys the tombstone of a deletion, and leaves a
/// move's bytes at the destination its committed row now names. It runs after
/// the commit and before the first cleanup step, so the window it cannot cover
/// is one object write wide.
pub async fn mark_committed(storage: &dyn BlobStorage, deletion_id: &str) -> anyhow::Result<()> {
    storage
        .put(&committed_key(deletion_id)?, &[])
        .await
        .map_err(|error| {
            anyhow::Error::new(error).context(format!(
                "failed to mark deletion {deletion_id} committed — a recovery pass would put its \
                 staged bytes back into the live namespace instead of destroying them"
            ))
        })?;
    Ok(())
}

/// Forget a deletion that has finished, whichever way it finished.
///
/// Best-effort by construction: the deletion is over, and a journal entry that
/// outlives it costs one restore attempt of some later pass that finds
/// nothing left to move.
pub async fn close(storage: &dyn BlobStorage, deletion_id: &str) {
    forget(storage, deletion_id).await;
}

/// Drop a journal entry, and answer whether it is gone.
///
/// The entry goes first, so that the leftover of an interruption is the inert
/// half. An entry that will not go keeps its marker: without it the entry would
/// read as an operation that never committed.
async fn forget(storage: &dyn BlobStorage, deletion_id: &str) -> bool {
    let (entry, marker) = match (journal_key(deletion_id), committed_key(deletion_id)) {
        (Ok(entry), Ok(marker)) => (entry, marker),
        (Err(error), _) | (_, Err(error)) => {
            tracing::warn!(deletion_id, %error, "failed to name a deletion journal key");
            return false;
        }
    };
    if let Err(error) = storage.delete(&entry).await {
        tracing::warn!(
            deletion_id,
            key = %entry,
            %error,
            "failed to drop a finished operation's journal entry; a later pass, or the next \
             operation on the same repository, tries again"
        );
        return false;
    }
    if let Err(error) = storage.delete(&marker).await {
        tracing::warn!(
            deletion_id,
            key = %marker,
            %error,
            "failed to drop the commit marker of an operation whose journal entry is gone; a \
             later startup pass drops it"
        );
    }
    true
}

/// What one recovery pass did, so the caller can say it in a single log line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Deletions that never committed: their bytes went back to the live names.
    pub restored: usize,
    /// Deletions that committed: their tombstones were destroyed.
    pub destroyed: usize,
    /// Repository deletions that lost their marker: the row is gone, so their
    /// bytes were left aside for `plombir-git list-tombstones` to show.
    pub tombstoned: usize,
    /// Moves that committed: their bytes were left at the destination the
    /// committed metadata names, and only the journal entry was dropped.
    pub kept: usize,
    /// Repository creates that never committed: their final paths were removed.
    pub discarded_creations: usize,
    /// Attachment uploads that never committed: their final blobs were removed.
    pub discarded_publications: usize,
    /// Leases released because the move, publication or mirror pass that took
    /// them is over.
    pub released_leases: usize,
    /// Account and organization deletions carried to their end.
    pub finished_retirements: usize,
    /// Account and organization deletions that could not be finished: the
    /// namespace is open again, with whatever had not been deleted yet.
    pub reopened_retirements: usize,
    /// Repositories gone with their account whose issues and pull requests were
    /// still to be deleted.
    pub purged_repositories: usize,
    /// Operations that are, or may be, still under way.
    pub retained: usize,
    /// Entries the pass could not read, could not decide, or could not finish.
    pub failed: usize,
}

/// What the deletion of an account or organization does when somebody else is
/// moving or deleting one of its repositories.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WhenBusy {
    /// Open the namespace again: the client is told, and can ask anew.
    GiveUp,
    /// Leave the claim for the next pass. Nobody would ask for the deletion
    /// anew, and it has already taken some of the repositories.
    KeepTheClaim,
}

/// What a pass did with the account or organization deletions it found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SettledRetirements {
    pub(crate) finished: usize,
    pub(crate) reopened: usize,
    /// Not this pass's to finish: somebody is at work, or that cannot be told.
    pub(crate) retained: usize,
    /// Neither: the namespace is still claimed, for the next pass to find.
    pub(crate) failed: usize,
}

/// The journal of the instance whose storage root is `repo_root`.
///
/// A deletion path that does not already hold a [`BlobStorage`] handle — the
/// mirror clone directory is one — still has to record itself in the same
/// journal the recovery pass reads. This is the one place that says which
/// backend that is, so a second caller cannot quietly file its entries into a
/// store nothing reads.
pub fn journal_at(repo_root: &Path) -> LocalBlobStorage {
    LocalBlobStorage::new(repo_root.to_path_buf())
}

/// The deletion ids the journal still holds an entry for.
///
/// The other reader of this journal is [`crate::deletion_inventory`], which
/// lists what an interrupted deletion left on disk *without* deciding anything
/// about it — and an entry here is precisely the case where a decision is
/// already owned: the recovery pass finishes those. Leaving them out is
/// what keeps the operator's list a list of things only a person can settle.
pub async fn journalled_deletion_ids(
    storage: &dyn BlobStorage,
) -> anyhow::Result<std::collections::BTreeSet<String>> {
    let prefix = BlobKey::from_segments([DELETED, JOURNAL])?;
    let entries = storage.list(Some(&prefix)).await?;
    Ok(entries
        .into_iter()
        .filter_map(|object| object.key.as_str().rsplit('/').next().map(str::to_owned))
        .collect())
}

/// Finish the deletions a previous run did not survive, under `repo_root`.
///
/// The local backend is rooted at `repo_root`, the same way the server builds
/// it, so the caller needs to know a storage root and nothing else.
#[cfg(test)]
pub(crate) async fn recover_interrupted_deletions_at(
    repo_root: &Path,
    older_than: Duration,
) -> RecoveryReport {
    let storage = journal_at(repo_root);
    recover_interrupted_deletions(&storage, older_than, None).await
}

/// Finish what a previous run did not survive. Runs at start, once the database
/// is ready: absence of a commit marker is not proof that a row is absent.
///
/// `older_than` is for entries that neither an [`crate::operation_lock`] nor a
/// server speaks for ([`INTERRUPTED_DELETION_AGE`]). Zero says that no other
/// process shares this storage.
pub async fn recover_interrupted_storage_at(
    db: &rg_db::DatabaseConnection,
    repo_root: &Path,
    older_than: Duration,
) -> RecoveryReport {
    let mode = if older_than.is_zero() {
        Mode::Alone
    } else {
        Mode::Start(older_than)
    };
    run_pass(db, repo_root, mode, &mut HashMap::new()).await
}

/// The passes a running server makes between its starts.
///
/// They settle what is proved abandoned: by the lock of a repository, an account
/// or an organization, or by the server that the entry names. What neither speaks
/// for can belong to an older version that is still running, and waits for the
/// next start.
#[derive(Default)]
pub struct RecoveryWatch {
    put_off: HashMap<String, Instant>,
}

impl RecoveryWatch {
    pub async fn pass(
        &mut self,
        db: &rg_db::DatabaseConnection,
        repo_root: &Path,
    ) -> RecoveryReport {
        run_pass(db, repo_root, Mode::Between, &mut self.put_off).await
    }
}

/// How long a running server leaves alone what it could not settle, so that a
/// disk that keeps refusing is not asked, and logged, every minute.
const PUT_OFF: Duration = Duration::from_secs(60 * 60);

/// What the looking for them is put off as: once in [`PUT_OFF`] is enough.
const UNPUBLISHED_ARCHIVES: &str = "unpublished archives";

/// What a pass may conclude about an operation without a lock.
#[derive(Clone, Copy)]
enum Mode {
    /// Nobody else uses this storage, so what holds no lock is over however
    /// young it is. It does not make up for a lock that could not be taken.
    Alone,
    /// Another server can be running: such an operation is over once it is this
    /// old, the rule its version had for it.
    Start(Duration),
    /// This server is running itself, and nothing can be concluded.
    Between,
}

/// One pass over everything interrupted.
pub(crate) struct RecoveryPass<'a> {
    repo_root: &'a Path,
    mode: Mode,
    put_off: &'a mut HashMap<String, Instant>,
}

/// Whether a pass may work on something now.
enum Permission {
    Granted(OperationLock),
    /// Somebody is at work on it.
    Busy,
    /// There is no telling, and it stays as it is.
    Unknown,
}

/// Keeps everybody else from an entry while it is being settled.
struct Hold {
    work: StorageWork,
    /// The lock of the server that began it, when that was another one.
    server: Option<OperationLock>,
}

impl Hold {
    async fn scope<F: Future>(&self, settling: F) -> F::Output {
        let settling = self.work.scope(settling);
        match &self.server {
            Some(server) => server.scope(settling).await,
            None => settling.await,
        }
    }
}

/// What became of the request behind an entry that is not about a repository.
enum Work {
    Over(Hold),
    UnderWay,
    /// There is no telling, and it stays as it is.
    Unknown,
}

impl Work {
    /// Ask this process alone.
    fn claim(entry: &DeletionJournalEntry) -> Self {
        let Some(work) = storage_work::claim(&entry.deletion_id) else {
            return Self::UnderWay;
        };
        let is_free = entry
            .staged
            .iter()
            .filter_map(StagedBytes::claimed_path)
            .all(|path| work.take(path));
        if !is_free {
            return Self::UnderWay;
        }
        Self::Over(Hold { work, server: None })
    }
}

/// Ask whether `server` is still at work on `entry`, and keep it from everybody
/// else when it is not.
async fn ask_about(repo_root: &Path, entry: &DeletionJournalEntry, server: i64) -> Work {
    let mut hold = match Work::claim(entry) {
        Work::Over(hold) => hold,
        other => return other,
    };
    // A request of this server that is not on its list has ended.
    if crate::lease::this_server().is_some_and(|this| this.number == server) {
        return Work::Over(hold);
    }
    match operation_lock::attempt(repo_root, Subject::Server(server)).await {
        Ok(Some(lock)) => {
            hold.server = Some(lock);
            Work::Over(hold)
        }
        Ok(None) => Work::UnderWay,
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                error = %format!("{error:#}"),
                "could not find out whether the server that began an interrupted operation is \
                 still running; everything it left stays as it is"
            );
            Work::Unknown
        }
    }
}

impl RecoveryPass<'_> {
    fn is_put_off(&self, what: &str) -> bool {
        self.put_off
            .get(what)
            .is_some_and(|until| Instant::now() < *until)
    }

    fn put_off(&mut self, what: &str) {
        self.put_off
            .insert(what.to_string(), Instant::now() + PUT_OFF);
    }

    async fn ask(&self, subject: Subject) -> Permission {
        match operation_lock::attempt(self.repo_root, subject).await {
            Ok(Some(lock)) => Permission::Granted(lock),
            Ok(None) => Permission::Busy,
            Err(error) => {
                tracing::warn!(
                    ?subject,
                    error = %format!("{error:#}"),
                    "could not find out whether an interrupted operation is still running; \
                     everything it left stays as it is"
                );
                Permission::Unknown
            }
        }
    }

    /// Ask for the claimed account or organization `subject`, whose claim is all
    /// that its deletion left. Counts in `settled` what has to stay.
    pub(crate) async fn take_claim(
        &mut self,
        subject: Subject,
        settled: &mut SettledRetirements,
    ) -> Option<OperationLock> {
        let key = format!("{subject:?}");
        if self.is_put_off(&key) {
            return None;
        }
        if !matches!(self.mode, Mode::Alone) && !operation_lock::is_known(self.repo_root, subject) {
            // No older version ever finished these, so there is no rule of its
            // own to go by.
            tracing::warn!(
                ?subject,
                "a deletion started by an older version did not finish, and whether that version \
                 is still running cannot be told from here; it is left claimed. Clear `deleted_at` \
                 in its row once no old server runs, and delete it again"
            );
            self.put_off(&key);
            settled.retained += 1;
            return None;
        }
        match self.ask(subject).await {
            Permission::Granted(lock) => Some(lock),
            Permission::Busy => {
                settled.retained += 1;
                None
            }
            Permission::Unknown => {
                self.put_off(&key);
                settled.failed += 1;
                None
            }
        }
    }

    /// Leave `subject` for a later pass: this one could not finish it.
    pub(crate) fn give_up_for_now(&mut self, subject: Subject) {
        self.put_off(&format!("{subject:?}"));
    }
}

async fn run_pass(
    db: &rg_db::DatabaseConnection,
    repo_root: &Path,
    mode: Mode,
    put_off: &mut HashMap<String, Instant>,
) -> RecoveryReport {
    put_off.retain(|_, until| Instant::now() < *until);
    let mut pass = RecoveryPass {
        repo_root,
        mode,
        put_off,
    };
    let storage = journal_at(repo_root);
    let mut report = settle_journal(&storage, Some(db), &mut pass).await;
    let bound = match mode {
        Mode::Alone => Some(Duration::ZERO),
        Mode::Start(bound) => Some(bound),
        Mode::Between => None,
    };
    if let Some(bound) = bound {
        remove_abandoned_stagings(repo_root, bound).await;
        let copies = crate::attachment::settle_deletion_copies(db, repo_root, bound).await;
        report.restored += copies.restored;
        report.failed += copies.failed;
    }
    // While the server runs too: a pipeline that is canceled leaves what its job
    // staged. By their age even when nobody else is there: a runner that staged one
    // before this start may still come to publish it.
    if !pass.is_put_off(UNPUBLISHED_ARCHIVES) {
        pass.put_off(UNPUBLISHED_ARCHIVES);
        let age = crate::staging::STALE_SPOOL_AGE;
        report.failed += crate::artifact::discard_unpublished_archives(db, repo_root, age).await;
    }
    // After the entries: one that was settled no longer speaks for its lease.
    match release_abandoned_transfer_leases(&storage, db, &mut pass).await {
        Ok(released) => report.released_leases += released,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "failed to release the transfer leases of a previous run; the repositories they \
                 name cannot be moved or deleted until they go stale"
            );
            report.failed += 1;
        }
    }
    match release_leases_of_dead_servers(&storage, db, &mut pass).await {
        Ok(released) => report.released_leases += released as usize,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "failed to release the leases of a server that is gone; the mirrors and uploads \
                 it was working on stay locked until the next pass, or until they run out"
            );
            report.failed += 1;
        }
    }
    if let Err(error) = finish_abandoned_retirements(db, &mut pass, &mut report).await {
        tracing::warn!(
            error = %format!("{error:#}"),
            "failed to finish the account and organization deletions of a previous run; they stay \
             claimed for the next pass"
        );
        report.failed += 1;
    }
    // Nobody misses these, and there can be many: a start does not wait for them.
    if !matches!(mode, Mode::Start(_)) {
        purge_deleted_repositories(db, &storage, &mut pass, &mut report).await;
    }
    report
}

/// Go on deleting what the repositories of deleted accounts left
/// ([`crate::repo::purge`]).
async fn purge_deleted_repositories(
    db: &rg_db::DatabaseConnection,
    storage: &dyn BlobStorage,
    pass: &mut RecoveryPass<'_>,
    report: &mut RecoveryReport,
) {
    use crate::repo::purge::Purged;

    let repositories = match rg_db::ops::repository_purge_ops::pending(db).await {
        Ok(repositories) => repositories,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "could not list the deleted repositories whose issues and pull requests are still \
                 to be deleted"
            );
            report.failed += 1;
            return;
        }
    };
    for repo_id in repositories {
        let key = format!("purge {repo_id}");
        if pass.is_put_off(&key) {
            continue;
        }
        match crate::repo::purge::purge(db, pass.repo_root, storage, repo_id).await {
            Ok(Purged::Done) => report.purged_repositories += 1,
            Ok(Purged::Busy) => report.retained += 1,
            Ok(Purged::NotGone) => {}
            Err(error) => {
                tracing::warn!(
                    repo_id,
                    error = %format!("{error:#}"),
                    "could not delete all that a deleted repository left; a later pass goes on \
                     with it"
                );
                pass.put_off(&key);
                report.failed += 1;
            }
        }
    }
}

/// Release what servers that are gone had leased: the publication of LFS objects
/// and registry blobs, and the passes of mirrors ([`crate::lease`]).
///
/// The proof is the lock of the file a server holds while it runs. Its files are
/// not proof of anything else, so a lease without a server's number is left to
/// run out, unless this server has the database to itself.
///
/// The file stays while the journal names its server: its lock is what keeps two
/// passes from settling the same entry.
async fn release_leases_of_dead_servers(
    storage: &dyn BlobStorage,
    db: &rg_db::DatabaseConnection,
    pass: &mut RecoveryPass<'_>,
) -> anyhow::Result<u64> {
    let mut released = 0;
    for server in crate::lease::announced_servers(pass.repo_root).await? {
        let subject = Subject::Server(server);
        let key = format!("{subject:?}");
        if pass.is_put_off(&key) {
            continue;
        }
        match pass.ask(subject).await {
            Permission::Granted(lock) => {
                let tokens = crate::lease::tokens_begin(server);
                released += rg_db::ops::lease_ops::release_of_server(db, &tokens).await?;
                if !is_named_in_the_journal(storage, server).await? {
                    operation_lock::remove_server_file(pass.repo_root, server, lock).await;
                }
            }
            Permission::Busy => {}
            Permission::Unknown => pass.put_off(&key),
        }
    }
    if matches!(pass.mode, Mode::Alone) {
        released += rg_db::ops::lease_ops::release_all(db).await?;
    }
    Ok(released)
}

/// Whether an entry that is still in the journal names `server`.
async fn is_named_in_the_journal(storage: &dyn BlobStorage, server: i64) -> anyhow::Result<bool> {
    for deletion_id in journalled_deletion_ids(storage).await? {
        // One that cannot be read can be anybody's.
        match read_entry_if_there(storage, &journal_key(&deletion_id)?).await {
            Ok(Some(entry)) if entry.server != Some(server) => {}
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

/// Finish the account and organization deletions nobody is working on.
///
/// They have no journal entry of their own. What they do to storage is one
/// repository deletion after another, each with its entry, and what they are is
/// the claim in the row; so this follows the journal pass, which has just
/// brought the repository in between to one side or the other.
async fn finish_abandoned_retirements(
    db: &rg_db::DatabaseConnection,
    pass: &mut RecoveryPass<'_>,
    report: &mut RecoveryReport,
) -> anyhow::Result<()> {
    let repo_root = pass.repo_root;
    let blob_storage = std::sync::Arc::new(journal_at(repo_root));
    // The layout `rg_http` serves the registry from.
    let oci_storage = crate::package_registry::oci::storage::OciStorage::from_backend(
        blob_storage.clone(),
        repo_root.join("_oci_uploads"),
        Some(repo_root.to_path_buf()),
    );
    // Organizations first: an account may not go while it owns one, and the two
    // can have been cut by the same stop.
    let organizations = crate::org::finish_interrupted_org_deletions(
        db,
        repo_root,
        blob_storage.as_ref(),
        &oci_storage,
        pass,
    )
    .await?;
    let accounts = crate::user::service::finish_interrupted_user_deletions(
        db,
        repo_root,
        blob_storage.as_ref(),
        &oci_storage,
        pass,
    )
    .await?;
    for settled in [organizations, accounts] {
        report.finished_retirements += settled.finished;
        report.reopened_retirements += settled.reopened;
        report.retained += settled.retained;
        report.failed += settled.failed;
    }
    forget_requests_without_a_claim(db, pass).await;
    Ok(())
}

/// Remove what is kept about deletions that are over, or never began.
async fn forget_requests_without_a_claim(
    db: &rg_db::DatabaseConnection,
    pass: &mut RecoveryPass<'_>,
) {
    use rg_db::entities::{organization, user};

    let subjects = match deletion_request::kept(pass.repo_root).await {
        Ok(subjects) => subjects,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "could not list who asked for deletions; what is left of the ones that are over \
                 stays for the next pass"
            );
            return;
        }
    };
    for subject in subjects {
        let key = format!("request {subject:?}");
        if pass.is_put_off(&key) {
            continue;
        }
        let lock = match pass.ask(subject).await {
            Permission::Granted(lock) => lock,
            Permission::Busy => continue,
            Permission::Unknown => {
                pass.put_off(&key);
                continue;
            }
        };
        let is_claimed = match subject {
            Subject::Account(id) => rg_db::read_decided::<user::Entity>(db, id)
                .await
                .map(|row| row.is_some_and(|row| row.deleted_at.is_some())),
            Subject::Organization(id) => rg_db::read_decided::<organization::Entity>(db, id)
                .await
                .map(|row| row.is_some_and(|row| row.deleted_at.is_some())),
            _ => continue,
        };
        match is_claimed {
            Ok(true) => {}
            Ok(false) => {
                lock.scope(deletion_request::forget(pass.repo_root, subject))
                    .await;
            }
            Err(error) => {
                tracing::warn!(
                    ?subject,
                    error = %format!("{error:#}"),
                    "could not find out whether a deletion is over; who asked for it is kept"
                );
                pass.put_off(&key);
            }
        }
    }
}

/// What the id of a move begins with when it holds its repository's lock. The
/// id is the token of its lease too, and the row has no other place to say so.
const LOCKED_MOVE: &str = "locked-";

/// A fresh id for the move of `repo_id` that is about to start.
pub(crate) fn new_move_id(repo_id: i64) -> String {
    let id = uuid::Uuid::new_v4().simple();
    if operation_lock::is_held(Subject::Repository(repo_id)) {
        format!("{LOCKED_MOVE}{id}")
    } else {
        id.to_string()
    }
}

/// Release the transfer leases nobody holds.
///
/// A move takes its lease, writes its journal entry under the lease's token,
/// and drops both when it ends. So a lease without an entry, whose move is no
/// longer running, belongs to one that died, either before the entry was written
/// or after it was settled. A lease whose entry is still there is left alone:
/// that move is unsettled, and another one on top of it would move bytes nobody
/// has accounted for.
async fn release_abandoned_transfer_leases(
    storage: &dyn BlobStorage,
    db: &rg_db::DatabaseConnection,
    pass: &mut RecoveryPass<'_>,
) -> anyhow::Result<usize> {
    let mut released = 0;
    for lease in rg_db::ops::repo_ops::list_transfer_leases(db).await? {
        let key = format!("lease {}", lease.token);
        if pass.is_put_off(&key) {
            continue;
        }
        if !lease.token.starts_with(LOCKED_MOVE) {
            let over = match pass.mode {
                Mode::Alone => true,
                Mode::Start(bound) => is_older_than(lease.since, bound),
                Mode::Between => {
                    tracing::warn!(
                        repo_id = lease.repo_id,
                        source = lease.source_namespace,
                        destination = lease.destination_namespace,
                        "a transfer that took no lock holds this repository, or an older version \
                         is still running it; the next start of this server releases it once it \
                         is an hour old"
                    );
                    pass.put_off(&key);
                    false
                }
            };
            if !over {
                continue;
            }
        }
        let lock = match pass.ask(Subject::Repository(lease.repo_id)).await {
            Permission::Granted(lock) => lock,
            Permission::Busy => continue,
            Permission::Unknown => {
                pass.put_off(&key);
                continue;
            }
        };
        let settled = lock.scope(release_settled_lease(pass.repo_root, storage, db, &lease));
        if matches!(settled.await?, Lease::Released) {
            released += 1;
        }
    }
    Ok(released)
}

/// What became of the lease of a move that is not running.
enum Lease {
    Released,
    /// Somebody released it first.
    Gone,
    /// Its move is still in the journal.
    Unsettled,
}

/// Release `lease` unless its move is still in the journal. The caller holds the
/// lock of its repository.
async fn release_settled_lease(
    repo_root: &Path,
    storage: &dyn BlobStorage,
    db: &rg_db::DatabaseConnection,
    lease: &rg_db::entities::repository_transfer_lease::Model,
) -> anyhow::Result<Lease> {
    // A token that is no entry's id has no entry.
    let recorded = match journal_key(&lease.token) {
        Ok(key) => storage.exists(&key).await?,
        Err(_) => false,
    };
    if recorded {
        return Ok(Lease::Unsettled);
    }
    // One that died before it had an entry may have moved `HEAD` already.
    crate::repo::service::settle_head(db, repo_root, lease.repo_id).await?;
    let released =
        rg_db::ops::repo_ops::release_transfer_lease(db, lease.repo_id, &lease.token).await?;
    Ok(if released {
        Lease::Released
    } else {
        Lease::Gone
    })
}

/// Settle what an earlier operation on `repo_id` left, for the one about to
/// begin, or refuse that one as a conflict.
///
/// Nothing may begin on top of an entry that is still there. A move would leave
/// it sending the bytes to an address that is no longer theirs, and a deletion
/// would drop the row that says where they belong.
///
/// The caller holds the repository's lock, so whoever left an entry under one is
/// gone. An entry without a lock can be an older version's, which takes none, and
/// waits for the next start. Where there are no file locks at all, every entry is
/// without one, and the single server that may run there left them itself.
pub(crate) async fn settle_before(
    repo_root: &Path,
    storage: &dyn BlobStorage,
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
) -> anyhow::Result<()> {
    let has_locks = operation_lock::is_held(Subject::Repository(repo_id));
    let mut is_over = true;
    let mut waits_for_a_start = false;
    for deletion_id in journalled_deletion_ids(storage).await? {
        let mut entry = match read_entry_if_there(storage, &journal_key(&deletion_id)?).await {
            Ok(Some(entry)) => entry,
            Ok(None) => continue,
            // Whose it is cannot be told, and one bad entry must not stop every
            // deletion on the instance. The pass reports it.
            Err(error) => {
                tracing::debug!(deletion_id, error = %format!("{error:#}"), "skipped an unreadable journal entry");
                continue;
            }
        };
        match repository_of(storage, Some(db), &deletion_id, &entry).await {
            Ok(Some(id)) if id == repo_id => {}
            Ok(_) => continue,
            Err(error) => {
                tracing::debug!(deletion_id, error = %format!("{error:#}"), "skipped a journal entry that names no live repository");
                continue;
            }
        }
        if has_locks && !entry.locked {
            tracing::warn!(
                deletion_id,
                repo_id,
                what = entry.what,
                "an operation that took no lock did not finish, or an older version is still \
                 running it; this repository is neither moved nor deleted until a start of this \
                 server settles that, once it is an hour old"
            );
            waits_for_a_start = true;
            continue;
        }
        entry.repo_id = Some(repo_id);
        is_over &= settle_unless_in_use(repo_root, storage, Some(db), &deletion_id, &entry)
            .await
            .is_some_and(|ended| ended.is_over);
    }
    for lease in rg_db::ops::repo_ops::list_transfer_leases(db).await? {
        if lease.repo_id != repo_id || (has_locks && !lease.token.starts_with(LOCKED_MOVE)) {
            continue;
        }
        let settled = release_settled_lease(repo_root, storage, db, &lease).await?;
        is_over &= !matches!(settled, Lease::Unsettled);
    }
    // Asking again does not help here, and neither does this server's next pass:
    // whoever is refused has to be told what does.
    if waits_for_a_start {
        return Err(crate::error::conflict(
            "an earlier move or deletion of this repository, started by an older version of the \
             server, is not finished, and trying again will not finish it; the server's \
             administrator has to stop every server of the older version and, once that \
             operation is an hour old, restart this one",
        ));
    }
    if is_over {
        return Ok(());
    }
    Err(crate::error::conflict(
        "an earlier move or deletion of this repository is not finished; the server log says what \
         it is waiting for",
    ))
}

/// Marks the error of a step that could not put back everything it had moved.
/// The journal entry has to outlive it: nothing else knows where the bytes are.
#[derive(Debug, thiserror::Error)]
#[error("part of its storage could not be put back")]
struct Unrestored;

/// `error`, marked unless everything was `restored`.
pub(crate) fn unless_restored(restored: bool, error: anyhow::Error) -> anyhow::Error {
    if restored {
        error
    } else {
        error.context(Unrestored)
    }
}

/// Marks the error of an operation whose last transaction may have committed.
/// Nothing was put back, and the journal entry waits for the database to answer.
#[derive(Debug, thiserror::Error)]
#[error("the database did not say whether the change was saved, so nothing was taken back")]
struct Undecided;

/// `error`, marked as one that leaves the outcome open. What it was typed as is
/// dropped: a conflict, say, would be told to the client as a refusal.
pub(crate) fn undecided(error: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("{error:#}").context(Undecided)
}

/// Whether a publication that failed with `error` has to keep its bytes, and the
/// journal entry `creation_id` with them.
///
/// The row that names them may be there, or on its way: the `COMMIT` was sent and
/// its answer was lost. Asking right now would get the answer of a database that
/// has just failed to give one, so the entry is what asks, at the next pass.
pub(crate) fn left_for_recovery(error: &anyhow::Error, what: &str, creation_id: &str) -> bool {
    if !error.is::<rg_db::CommitOutcomeUnknown>() {
        return false;
    }
    tracing::error!(
        what,
        creation_id,
        error = %format!("{error:#}"),
        "it is not known whether the row of a publication was saved; its bytes were left in \
         place for the next recovery pass"
    );
    true
}

/// What became of a row that was to be deleted, and with it of the bytes that
/// were set aside for the deletion.
pub enum RowDeletion {
    /// The row is gone, and so may the bytes be. `false` when there was none
    /// to delete: somebody else's deletion took it.
    Deleted(bool),
    /// The row is as it was, and the error says why. The bytes go back.
    Refused(anyhow::Error),
    /// It could be either. Nothing moves, and the journal entry stays.
    Undecided(anyhow::Error),
}

/// What the `answer` to the deletion of row `id` says about it.
///
/// An error does not say that the row is still there when it comes from the
/// `COMMIT`. Bytes put back for a deleted row are named by nothing and never
/// found again, so such an answer is followed by the question itself. No other
/// writer may bring the row back meanwhile, which no one can: ids are not
/// reused.
pub async fn row_deletion<E>(
    db: &rg_db::DatabaseConnection,
    id: i64,
    answer: anyhow::Result<bool>,
) -> RowDeletion
where
    E: EntityTrait,
    E::PrimaryKey: PrimaryKeyTrait<ValueType = i64>,
{
    let error = match answer {
        Ok(deleted) => return RowDeletion::Deleted(deleted),
        Err(error) => error,
    };
    if !error.is::<rg_db::CommitOutcomeUnknown>() {
        return RowDeletion::Refused(error);
    }
    match rg_db::read_decided::<E>(db, id).await {
        Ok(None) => RowDeletion::Deleted(true),
        Ok(Some(_)) => RowDeletion::Refused(error),
        Err(unanswered) => {
            tracing::error!(
                table = E::default().table_name(),
                id,
                error = %format!("{error:#}"),
                unanswered = %format!("{unanswered:#}"),
                "the deletion of a row ended with an error, and the database does not say whether \
                 it was made; the bytes set aside for it stay there until recovery"
            );
            RowDeletion::Undecided(undecided(&error))
        }
    }
}

/// Whether the operation that failed with `error` left bytes where only its
/// journal entry can find them.
pub(crate) fn left_bytes_behind(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Unrestored>().is_some() || error.downcast_ref::<Undecided>().is_some()
}

/// What became of one journal entry.
#[derive(Clone, Copy)]
enum Settled {
    Restored,
    Destroyed,
    /// The bytes of a deleted repository stay aside; what it still owed the
    /// database was settled.
    Tombstoned,
    /// A committed move or creation needs no work in storage at all.
    Kept,
    /// A repository path whose row never committed was removed.
    DiscardedCreation,
    /// A blob whose row never committed was removed.
    DiscardedPublication,
    /// Not settled, and logged with the reason; the entry stays.
    Failed,
}

/// How settling one entry ended.
struct Ended {
    settled: Settled,
    /// Whether the entry is gone as well. Bytes that are where they belong and an
    /// entry that still speaks of them do not make a finished operation.
    is_over: bool,
}

impl Ended {
    const FAILED: Self = Self {
        settled: Settled::Failed,
        is_over: false,
    };
}

impl RecoveryReport {
    fn count(&mut self, settled: Settled) {
        *match settled {
            Settled::Restored => &mut self.restored,
            Settled::Destroyed => &mut self.destroyed,
            Settled::Tombstoned => &mut self.tombstoned,
            Settled::Kept => &mut self.kept,
            Settled::DiscardedCreation => &mut self.discarded_creations,
            Settled::DiscardedPublication => &mut self.discarded_publications,
            Settled::Failed => &mut self.failed,
        } += 1;
    }
}

/// Whether `moment` is provably at least `bound` ago.
///
/// One in the future (clock skew, a restored volume) is not, for the same reason
/// the staging sweep keeps a spool it cannot age: this pass exists to repair an
/// inconsistency, not to become one.
fn is_older_than(moment: DateTime<Utc>, bound: Duration) -> bool {
    Utc::now()
        .signed_duration_since(moment)
        .to_std()
        .is_ok_and(|age| age >= bound)
}

/// Settle the journal entries whose operation is over.
///
/// Never fatal. An entry that cannot be read or cannot be acted on is counted
/// and logged with the names an operator needs, and the pass moves on: refusing
/// to serve because one tombstone is stuck is strictly worse than serving with
/// it still there.
async fn settle_journal(
    storage: &dyn BlobStorage,
    db: Option<&rg_db::DatabaseConnection>,
    pass: &mut RecoveryPass<'_>,
) -> RecoveryReport {
    let mut report = RecoveryReport::default();
    let deletion_ids = match journalled_deletion_ids(storage).await {
        Ok(deletion_ids) => deletion_ids,
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "failed to read the deletion journal; deletions interrupted by a previous stop \
                 were not finished"
            );
            report.failed += 1;
            return report;
        }
    };

    for deletion_id in deletion_ids {
        if pass.is_put_off(&deletion_id) {
            continue;
        }
        let Some(ended) = settle_if_over(storage, db, pass, &deletion_id, &mut report).await else {
            continue;
        };
        report.count(ended.settled);
        if !ended.is_over {
            pass.put_off(&deletion_id);
            if !matches!(ended.settled, Settled::Failed) {
                report.failed += 1;
            }
        }
    }

    match pass.mode {
        Mode::Alone => report.failed += discard_orphan_markers(storage, Duration::ZERO).await,
        Mode::Start(bound) => report.failed += discard_orphan_markers(storage, bound).await,
        Mode::Between => {}
    }
    report
}

/// Settle one entry, or answer nothing when it is not this pass's to settle.
async fn settle_if_over(
    storage: &dyn BlobStorage,
    db: Option<&rg_db::DatabaseConnection>,
    pass: &mut RecoveryPass<'_>,
    deletion_id: &str,
    report: &mut RecoveryReport,
) -> Option<Ended> {
    let unreadable = |error: anyhow::Error| {
        tracing::warn!(
            deletion_id,
            error = %format!("{error:#}"),
            "failed to read a deletion journal entry; the bytes it names were left exactly where \
             the interrupted deletion put them"
        );
        Some(Ended::FAILED)
    };
    let key = match journal_key(deletion_id) {
        Ok(key) => key,
        Err(error) => return unreadable(error),
    };
    let entry = match read_entry_if_there(storage, &key).await {
        Ok(entry) => entry?,
        Err(error) => return unreadable(error),
    };

    let repository = entry.repository();
    if let (Some(server), None) = (entry.server, repository) {
        let hold = match ask_about(pass.repo_root, &entry, server).await {
            Work::Over(hold) => hold,
            Work::UnderWay => {
                report.retained += 1;
                return None;
            }
            Work::Unknown => return Some(Ended::FAILED),
        };
        // Read again: whoever was at work until now may have finished it.
        let entry = match read_entry_if_there(storage, &key).await {
            Ok(entry) => entry?,
            Err(error) => return unreadable(error),
        };
        match is_wanted_by_another_creation(storage, pass.repo_root, &entry).await {
            Ok(false) => {}
            Ok(true) => {
                report.retained += 1;
                return None;
            }
            Err(error) => return unreadable(error),
        }
        let settling = settle_unless_in_use(pass.repo_root, storage, db, deletion_id, &entry);
        return or_retained(hold.scope(settling).await, report);
    }
    if !(entry.locked && repository.is_some()) {
        let over = match pass.mode {
            Mode::Alone => true,
            Mode::Start(bound) => is_older_than(entry.staged_at, bound),
            Mode::Between => {
                if repository.is_some() {
                    tracing::warn!(
                        deletion_id,
                        what = entry.what,
                        "an operation that took no lock did not finish, or an older version is \
                         still running it; the next start of this server settles it once it is an \
                         hour old"
                    );
                    pass.put_off(deletion_id);
                }
                return None;
            }
        };
        if !over {
            report.retained += 1;
            return None;
        }
    }

    let repo_id = match repository_of(storage, db, deletion_id, &entry).await {
        Ok(Some(repo_id)) => repo_id,
        Ok(None) => {
            let settling = settle_unless_in_use(pass.repo_root, storage, db, deletion_id, &entry);
            return or_retained(settling.await, report);
        }
        Err(error) => {
            tracing::warn!(
                deletion_id,
                what = entry.what,
                error = %format!("{error:#}"),
                "failed to find out which repository an interrupted operation is about; its bytes \
                 were left where they are"
            );
            return Some(Ended::FAILED);
        }
    };
    let lock = match pass.ask(Subject::Repository(repo_id)).await {
        Permission::Granted(lock) => lock,
        Permission::Busy => {
            report.retained += 1;
            return None;
        }
        Permission::Unknown => return Some(Ended::FAILED),
    };
    // Read again: whoever held the lock until now may have settled it.
    let mut entry = match read_entry_if_there(storage, &key).await {
        Ok(entry) => entry?,
        Err(error) => return unreadable(error),
    };
    entry.repo_id = Some(repo_id);
    let settling = settle_unless_in_use(pass.repo_root, storage, db, deletion_id, &entry);
    or_retained(lock.scope(settling).await, report)
}

/// Count an entry that was left for the next pass.
fn or_retained(ended: Option<Ended>, report: &mut RecoveryReport) -> Option<Ended> {
    if ended.is_none() {
        report.retained += 1;
    }
    ended
}

/// Whether another server is creating a repository at the path `entry` claimed.
///
/// The request behind `entry` is over, and has no row to show for it. The same
/// name can have been asked for again since, and until that one has its row,
/// only its entry says that the directory is not ours to remove. A creation of
/// this server is not looked for: it holds the path ([`Work::claim`]).
async fn is_wanted_by_another_creation(
    storage: &dyn BlobStorage,
    repo_root: &Path,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<bool> {
    let claimed = |entry: &DeletionJournalEntry| {
        let path = entry.staged.iter().find_map(StagedBytes::claimed_path);
        path.map(str::to_owned)
    };
    let Some(path) = claimed(entry) else {
        return Ok(false);
    };
    let this = crate::lease::this_server().map(|this| this.number);
    for deletion_id in journalled_deletion_ids(storage).await? {
        if deletion_id == entry.deletion_id {
            continue;
        }
        let other = match read_entry_if_there(storage, &journal_key(&deletion_id)?).await {
            Ok(Some(other)) if claimed(&other).as_ref() == Some(&path) => other,
            // One that cannot be read is reported by its own turn.
            _ => continue,
        };
        let server = other.server.filter(|server| Some(*server) != this);
        if let Some(server) = server {
            let subject = Subject::Server(server);
            // The dead server of `entry` is locked by whoever asks this.
            if Some(server) != entry.server
                && operation_lock::attempt(repo_root, subject).await?.is_none()
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The repository `entry` is settled under the lock of, if it is about one.
///
/// The entry of a move from before the id was recorded names two addresses. The
/// destination is asked about first, because a row there is what a committed move
/// leaves, while the source can have been taken since. That only finds the row:
/// which of the two it ends up at is decided under its lock. A committed one needs
/// no row at all.
async fn repository_of(
    storage: &dyn BlobStorage,
    db: Option<&rg_db::DatabaseConnection>,
    deletion_id: &str,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<Option<i64>> {
    if entry.disposition != Disposition::Keep
        || entry.repo_id.is_some()
        || storage.exists(&committed_key(deletion_id)?).await?
    {
        return Ok(entry.repository());
    }
    let (source, destination) = addresses(entry)?;
    for address in [destination, source] {
        if let Some(repo_id) = live_repository_at(asked(db)?, address).await? {
            return Ok(Some(repo_id));
        }
    }
    anyhow::bail!(
        "no live repository is at {} or at {}",
        source.display(),
        destination.display()
    )
}

/// The two paths of the Git directory a move entry begins with.
fn addresses(entry: &DeletionJournalEntry) -> anyhow::Result<(&Path, &Path)> {
    let Some(StagedBytes::Path { live, staged }) = entry.staged.first() else {
        anyhow::bail!("a repository move entry does not begin with the Git directory");
    };
    Ok((Path::new(live), Path::new(staged)))
}

/// [`settle_entry`], under the lock of the mirror's clone that `entry` names, if
/// it names one. Nothing while somebody is at that clone, and then nothing has
/// changed: the git of a server that was killed can outlive it.
///
/// Where there are no file locks the word of this process has to do, as it does
/// for the passes of the mirror there.
async fn settle_unless_in_use(
    repo_root: &Path,
    storage: &dyn BlobStorage,
    db: Option<&rg_db::DatabaseConnection>,
    deletion_id: &str,
    entry: &DeletionJournalEntry,
) -> Option<Ended> {
    let settling = settle_entry(storage, db, deletion_id, entry);
    let clone = entry.mirror_clone().map(Subject::MirrorClone);
    let Some(clone) = clone.filter(|clone| operation_lock::held_on(*clone).is_none()) else {
        return Some(settling.await);
    };
    match operation_lock::take(repo_root, clone).await {
        Ok(lock) => Some(lock.scope(settling).await),
        Err(error) if operation_lock::is_busy(&error) => {
            tracing::info!(
                deletion_id,
                what = entry.what,
                "an interrupted operation waits for the git that is still at the clone of a mirror"
            );
            None
        }
        Err(error) => {
            tracing::warn!(
                deletion_id,
                what = entry.what,
                error = %format!("{error:#}"),
                "could not find out whether a git is still at the clone of a mirror; everything an \
                 interrupted operation left stays as it is"
            );
            Some(Ended::FAILED)
        }
    }
}

/// Bring the operation behind `entry` to one of its two ends and forget it.
/// Whoever calls this has made sure that nobody is running it.
async fn settle_entry(
    storage: &dyn BlobStorage,
    db: Option<&rg_db::DatabaseConnection>,
    deletion_id: &str,
    entry: &DeletionJournalEntry,
) -> Ended {
    let settled = match entry.disposition {
        Disposition::Destroy | Disposition::Keep => {
            settle_moved_bytes(storage, db, deletion_id, entry).await
        }
        Disposition::RepositoryCreation
        | Disposition::AttachmentCreation
        | Disposition::ArtifactCreation
        | Disposition::CacheCreation
        | Disposition::PackageFileCreation
        | Disposition::ReleaseAssetCreation => {
            settle_creation(storage, db, deletion_id, entry).await
        }
    };
    if matches!(settled, Settled::Failed) {
        return Ended::FAILED;
    }
    Ended {
        settled,
        is_over: forget(storage, deletion_id).await,
    }
}

async fn settle_creation(
    storage: &dyn BlobStorage,
    db: Option<&rg_db::DatabaseConnection>,
    deletion_id: &str,
    entry: &DeletionJournalEntry,
) -> Settled {
    let Some(db) = db else {
        tracing::warn!(
            deletion_id,
            what = entry.what,
            "storage publication recovery needs the database; its bytes were left in place rather \
             than guessed about"
        );
        return Settled::Failed;
    };
    let owner_exists = match entry.disposition {
        Disposition::RepositoryCreation => repository_creation_exists(db, entry).await,
        Disposition::AttachmentCreation => attachment_creation_exists(db, entry).await,
        Disposition::ArtifactCreation => artifact_creation_exists(db, entry).await,
        Disposition::CacheCreation => cache_creation_exists(db, entry).await,
        Disposition::PackageFileCreation => package_file_creation_exists(db, entry).await,
        Disposition::ReleaseAssetCreation => release_asset_creation_exists(db, entry).await,
        Disposition::Destroy | Disposition::Keep => {
            unreachable!("only creations are settled here")
        }
    };
    let is_repository = entry.disposition == Disposition::RepositoryCreation;
    match owner_exists {
        Ok(true) => {
            tracing::info!(
                deletion_id,
                what = entry.what,
                "left published bytes where their committed metadata names them"
            );
            Settled::Kept
        }
        Ok(false) if is_repository => {
            if discard_uncommitted_repository_creation(storage, entry).await {
                Settled::DiscardedCreation
            } else {
                Settled::Failed
            }
        }
        Ok(false) => {
            if discard_uncommitted_publication(storage, entry).await {
                Settled::DiscardedPublication
            } else {
                Settled::Failed
            }
        }
        Err(error) => {
            tracing::warn!(
                deletion_id,
                what = entry.what,
                error = %format!("{error:#}"),
                "failed to check whether an interrupted storage publication committed; its bytes \
                 were left in place"
            );
            Settled::Failed
        }
    }
}

async fn settle_moved_bytes(
    storage: &dyn BlobStorage,
    db: Option<&rg_db::DatabaseConnection>,
    deletion_id: &str,
    entry: &DeletionJournalEntry,
) -> Settled {
    let verdict = match decide(storage, db, deletion_id, entry).await {
        Ok(verdict) => verdict,
        Err(error) => {
            tracing::warn!(
                deletion_id,
                what = entry.what,
                error = %format!("{error:#}"),
                "failed to find out which way an interrupted operation went; its bytes were left \
                 where they are rather than guessed about"
            );
            return Settled::Failed;
        }
    };
    let (finished, settled) = match verdict {
        Verdict::Restore => (restore(storage, entry).await, Settled::Restored),
        Verdict::Destroy => {
            let destroyed = destroy(storage, entry).await;
            (
                settle_deleted_repository(db, entry).await && destroyed,
                Settled::Destroyed,
            )
        }
        Verdict::Tombstone => (
            settle_deleted_repository(db, entry).await,
            Settled::Tombstoned,
        ),
        Verdict::Keep => (true, Settled::Kept),
    };
    if !finished || !settle_head_of_move(db, deletion_id, entry).await {
        return Settled::Failed;
    }
    match settled {
        Settled::Kept => tracing::info!(
            deletion_id,
            what = entry.what,
            "left the bytes of an interrupted move where its committed metadata already names them"
        ),
        Settled::Tombstoned => tracing::warn!(
            deletion_id,
            what = entry.what,
            "a repository was deleted by a run that stopped before recording it; its bytes stay \
             aside, and `plombir-git list-tombstones` lists them"
        ),
        _ => {}
    }
    settled
}

/// Put `HEAD` of a repository whose move is settled where its row says.
///
/// A move can change the default branch along with the address, and `HEAD` goes
/// first. The entry does not say so, and need not: the row has either both or
/// neither. `false` when the row did not answer, and the entry has to stay.
async fn settle_head_of_move(
    db: Option<&rg_db::DatabaseConnection>,
    deletion_id: &str,
    entry: &DeletionJournalEntry,
) -> bool {
    let (Disposition::Keep, Some(db), Some(repo_id)) = (entry.disposition, db, entry.repo_id)
    else {
        return true;
    };
    let source = addresses(entry).map(|(source, _)| source);
    let Some(repo_root) = source.ok().and_then(|path| path.parent()?.parent()) else {
        return true;
    };
    let settled = crate::repo::service::settle_head(db, repo_root, repo_id).await;
    if let Err(error) = &settled {
        tracing::warn!(
            deletion_id,
            repo_id,
            error = %format!("{error:#}"),
            "the bytes of an interrupted move are in place, but not whether its default branch \
             changed is known; it is asked again"
        );
    }
    settled.is_ok()
}

/// The pass over the journal alone, the way a start beside another server makes
/// it. No test here has anybody else at work, so the locks may be anywhere.
#[cfg(test)]
async fn recover_interrupted_deletions(
    storage: &dyn BlobStorage,
    older_than: Duration,
    db: Option<&rg_db::DatabaseConnection>,
) -> RecoveryReport {
    let locks = tempfile::tempdir().unwrap();
    let mut put_off = HashMap::new();
    let mut pass = RecoveryPass {
        repo_root: locks.path(),
        mode: if older_than.is_zero() {
            Mode::Alone
        } else {
            Mode::Start(older_than)
        },
        put_off: &mut put_off,
    };
    settle_journal(storage, db, &mut pass).await
}

/// Which way the operation behind an entry went, and so what its bytes are owed.
enum Verdict {
    /// The metadata never changed: back to the name it still looks at.
    Restore,
    /// The metadata is gone: nothing names these bytes.
    Destroy,
    /// A repository is gone, but nothing recorded it: aside, for an operator.
    Tombstone,
    /// The metadata names the place the bytes were moved to.
    Keep,
}

/// Decide an entry whose bytes were moved aside.
///
/// The marker decides when it is there. Without one the row is asked, and asked in
/// a way that waits for a `COMMIT` the dead process may have sent
/// ([`rg_db::read_decided`]). An error is doubt, and the caller leaves everything
/// as it is. Without its row, what was smaller than a repository is destroyed, as
/// somebody had asked, and a repository waits for an operator.
///
/// An entry that names no row, because an older version wrote it or
/// because there is none, has its bytes put back unasked: they are under private
/// keys, so being wrong costs space.
async fn decide(
    storage: &dyn BlobStorage,
    db: Option<&rg_db::DatabaseConnection>,
    deletion_id: &str,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<Verdict> {
    let committed = storage.exists(&committed_key(deletion_id)?).await?;
    match (committed, entry.disposition) {
        (true, Disposition::Destroy) => Ok(Verdict::Destroy),
        (true, Disposition::Keep) => Ok(Verdict::Keep),
        (false, Disposition::Destroy) => {
            if let Some(row) = &entry.row {
                return Ok(if row.is_there(asked(db)?).await? {
                    Verdict::Restore
                } else {
                    Verdict::Destroy
                });
            }
            let Some(repo_id) = entry.deleted_repository() else {
                return Ok(Verdict::Restore);
            };
            match rg_db::read_decided::<Repository>(asked(db)?, repo_id).await? {
                Some(repo) if repo.deleted_at.is_none() => Ok(Verdict::Restore),
                _ => Ok(Verdict::Tombstone),
            }
        }
        (false, Disposition::Keep) => decide_move(asked(db)?, entry).await,
        (
            _,
            Disposition::RepositoryCreation
            | Disposition::AttachmentCreation
            | Disposition::ArtifactCreation
            | Disposition::CacheCreation
            | Disposition::PackageFileCreation
            | Disposition::ReleaseAssetCreation,
        ) => anyhow::bail!("a creation entry has no bytes moved aside"),
    }
}

/// The database an undecided entry needs an answer from.
fn asked(db: Option<&rg_db::DatabaseConnection>) -> anyhow::Result<&rg_db::DatabaseConnection> {
    db.ok_or_else(|| anyhow::anyhow!("only the database can say what became of the row"))
}

/// Decide a move without a marker by the address its repository has now.
///
/// The row changes its address in one transaction, after every byte has moved.
/// So a row still at the source means the move never committed, and any other
/// address means it did — the destination, or somewhere a later move took it
/// from there.
async fn decide_move(
    db: &rg_db::DatabaseConnection,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<Verdict> {
    let (source, destination) = addresses(entry)?;
    let repo_id = entry
        .repo_id
        .ok_or_else(|| anyhow::anyhow!("a repository move entry names no repository"))?;

    let live = rg_db::read_decided::<Repository>(db, repo_id)
        .await?
        .filter(|repository| repository.deleted_at.is_none());
    let Some(repository) = live else {
        // Deleted since. The deletion took the bytes from the address the row
        // had, so bytes still at the destination were never committed there.
        anyhow::ensure!(
            !tokio::fs::try_exists(destination).await?,
            "repository {repo_id} is deleted and its directory is still at {}",
            destination.display()
        );
        return Ok(Verdict::Keep);
    };
    let namespace =
        crate::repo::service::repository_namespace_name(db, repository.owner_id, repository.org_id)
            .await?;
    let (source_namespace, source_name) = repository_address(source)?;
    if namespace == source_namespace && repository.name == source_name {
        Ok(Verdict::Restore)
    } else {
        Ok(Verdict::Keep)
    }
}

/// The `<namespace>` and `<name>` of a `<repo root>/<namespace>/<name>.git`.
fn repository_address(path: &Path) -> anyhow::Result<(&str, &str)> {
    let name = path
        .file_name()
        .and_then(|file| file.to_str())
        .and_then(|file| file.strip_suffix(".git"));
    let namespace = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|namespace| namespace.to_str());
    namespace.zip(name).ok_or_else(|| {
        anyhow::anyhow!(
            "{} is not a <namespace>/<name>.git path, so no row can be asked about it",
            path.display()
        )
    })
}

/// Settle what a repository deletion owes the database after its row is gone.
///
/// The deletion does this itself once it has committed, and a run that died
/// there did not: the code index would go on holding the source of a deleted
/// repository, and the repository it was forked from would go on counting it.
/// Answers whether nothing is owed any more.
async fn settle_deleted_repository(
    db: Option<&rg_db::DatabaseConnection>,
    entry: &DeletionJournalEntry,
) -> bool {
    let (Some(db), Some(repo_id)) = (db, entry.deleted_repository()) else {
        return true;
    };
    let settled = async {
        crate::search::code_indexer::CodeIndexer::new(db.clone())
            .delete_repository_index(repo_id)
            .await?;
        if let Some(origin) = rg_db::ops::repo_ops::origin_of_retired(db, repo_id).await? {
            rg_db::ops::repo_ops::update_forks_count(db, origin).await?;
        }
        anyhow::Ok(())
    }
    .await;
    if let Err(error) = settled {
        tracing::warn!(
            deletion_id = entry.deletion_id,
            repo_id,
            error = %format!("{error:#}"),
            "failed to clear the code index or the fork count of a deleted repository"
        );
        return false;
    }
    true
}

/// Whether the directory a creation entry names belongs to a live repository.
///
/// The entry's `(owner_id, org_id, name)` is the identity of the create that
/// died, and it answers only "did *that* create commit". The directory is
/// addressed by path, and a path is spelled from a **name**: once the account
/// is gone and its name registered again, the same path is the new holder's
/// repository while the old id still answers "absent". So a "no" by id is
/// followed by the question the removal actually depends on — does any live
/// row resolve to this path today (F67).
///
/// An error is doubt, and the caller leaves the bytes and the entry alone.
async fn repository_creation_exists(
    db: &rg_db::DatabaseConnection,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<bool> {
    let [StagedBytes::RepositoryCreation {
        path,
        owner_id,
        org_id,
        name,
        ..
    }] = entry.staged.as_slice()
    else {
        anyhow::bail!("repository creation journal entry has an invalid payload");
    };
    let repository =
        rg_db::ops::repo_ops::find_decided_in_namespace(db, *owner_id, *org_id, name).await?;
    if repository.is_some() {
        return Ok(true);
    }

    let Some(repo_id) = live_repository_at(db, Path::new(path)).await? else {
        return Ok(false);
    };
    tracing::warn!(
        deletion_id = entry.deletion_id,
        what = entry.what,
        path,
        repo_id,
        "the path of an interrupted repository creation belongs to another live repository now; \
         its directory was left alone"
    );
    Ok(true)
}

/// The id of the live repository whose bytes sit at `path`, a
/// `<repo root>/<namespace>/<name>.git`.
///
/// Fails — rather than answering "nobody" — when the path cannot be read as
/// that shape, and when a live row matches it in every way but letter case:
/// whether those two spellings are one directory is the filesystem's answer,
/// and the caller is about to delete recursively.
async fn live_repository_at(
    db: &rg_db::DatabaseConnection,
    path: &Path,
) -> anyhow::Result<Option<i64>> {
    use rg_db::ops::{org_ops, owner_name_ops, repo_ops, user_ops};

    let (namespace, name) = repository_address(path)?;

    // Users and organizations share the directory tree, so both are asked, by
    // the exact spelling and by the folded one. A name that predates the case
    // rule holds no folded key and is found only by the first two lookups.
    let mut users = Vec::new();
    let mut orgs = Vec::new();
    users.extend(user_ops::find_by_username(db, namespace).await?);
    orgs.extend(org_ops::get_org_by_name(db, namespace).await?);
    if let Some((kind, id)) = owner_name_ops::find_holder_in_any_case(db, namespace).await? {
        if kind == "org" {
            orgs.extend(org_ops::get_org(db, id).await?);
        } else {
            users.extend(user_ops::find_by_id(db, id).await?);
        }
    }
    let holders = users
        .into_iter()
        .map(|user| (user.id, None, user.username))
        .chain(
            orgs.into_iter()
                .map(|org| (org.owner_id, Some(org.id), org.name)),
        );

    let mut differs_by_case = None;
    for (owner_id, org_id, holder) in holders {
        for repository in
            repo_ops::find_in_namespace_in_any_case(db, owner_id, org_id, name).await?
        {
            if holder == namespace && repository.name == name {
                return Ok(Some(repository.id));
            }
            differs_by_case = Some(format!("{holder}/{}", repository.name));
        }
    }
    if let Some(live) = differs_by_case {
        anyhow::bail!(
            "live repository {live} differs from {} only by letter case, and the two may be one \
             directory",
            path.display()
        );
    }
    Ok(None)
}

async fn attachment_creation_exists(
    db: &rg_db::DatabaseConnection,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<bool> {
    let [StagedBytes::AttachmentCreation { blob_key }] = entry.staged.as_slice() else {
        anyhow::bail!("attachment creation journal entry has an invalid payload");
    };
    rg_db::ops::attachment_ops::exists_by_blob_key(db, blob_key).await
}

async fn artifact_creation_exists(
    db: &rg_db::DatabaseConnection,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<bool> {
    let [StagedBytes::ArtifactCreation { blob_key }] = entry.staged.as_slice() else {
        anyhow::bail!("CI artifact creation journal entry has an invalid payload");
    };
    rg_db::ops::artifact_ops::exists_by_file_path(db, blob_key).await
}

async fn cache_creation_exists(
    db: &rg_db::DatabaseConnection,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<bool> {
    let [StagedBytes::CacheCreation { path, repo_id }] = entry.staged.as_slice() else {
        anyhow::bail!("CI cache creation journal entry has an invalid payload");
    };
    rg_db::ops::ci_retention_ops::exists_by_file_path(db, *repo_id, path).await
}

async fn package_file_creation_exists(
    db: &rg_db::DatabaseConnection,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<bool> {
    let [StagedBytes::PackageFileCreation { blob_key }] = entry.staged.as_slice() else {
        anyhow::bail!("package file creation journal entry has an invalid payload");
    };
    rg_db::ops::package_file_ops::exists_by_storage_path(db, blob_key).await
}

async fn release_asset_creation_exists(
    db: &rg_db::DatabaseConnection,
    entry: &DeletionJournalEntry,
) -> anyhow::Result<bool> {
    use rg_db::entities::release_asset;
    use sea_orm::ColumnTrait as _;
    let [StagedBytes::ReleaseAssetCreation { asset_id, .. }] = entry.staged.as_slice() else {
        anyhow::bail!("release asset creation journal entry has an invalid payload");
    };
    let row = sea_orm::Condition::all().add(release_asset::Column::Id.eq(*asset_id));
    Ok(rg_db::find_decided::<release_asset::Entity>(db, row)
        .await?
        .is_some())
}

async fn discard_uncommitted_repository_creation(
    storage: &dyn BlobStorage,
    entry: &DeletionJournalEntry,
) -> bool {
    let [StagedBytes::RepositoryCreation {
        path, lfs_objects, ..
    }] = entry.staged.as_slice()
    else {
        return false;
    };
    let path = Path::new(path);
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                path = %path.display(),
                %error,
                "failed to inspect the path of an interrupted repository creation"
            );
            return false;
        }
    };
    if !metadata.is_dir() {
        tracing::warn!(
            deletion_id = entry.deletion_id,
            what = entry.what,
            path = %path.display(),
            "refused to discard an interrupted repository creation path that is not a directory"
        );
        return false;
    }
    // While the directory is there nobody else can have the name. Once it is
    // gone these keys can be somebody's, which is also why an entry without a
    // directory leaves them alone.
    if !discard_lfs_copies(storage, entry, lfs_objects).await {
        return false;
    }
    match operation_lock::remove_dir_all(path).await {
        Ok(()) => {
            tracing::info!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                path = %path.display(),
                "discarded a repository path whose interrupted creation never committed"
            );
            true
        }
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                path = %path.display(),
                %error,
                "failed to discard a repository path whose interrupted creation never committed"
            );
            false
        }
    }
}

/// Remove the LFS objects copied for a fork that was not made, and answer
/// whether none is left.
async fn discard_lfs_copies(
    storage: &dyn BlobStorage,
    entry: &DeletionJournalEntry,
    keys: &[String],
) -> bool {
    let mut all_gone = true;
    for key in keys {
        let deleted = match BlobKey::new(key) {
            Ok(key) => storage.delete(&key).await.map_err(anyhow::Error::from),
            Err(error) => Err(error.into()),
        };
        if let Err(error) = deleted {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                key,
                error = %format!("{error:#}"),
                "failed to remove an LFS object copied for a fork that was not made"
            );
            all_gone = false;
        }
    }
    all_gone
}

async fn discard_uncommitted_publication(
    storage: &dyn BlobStorage,
    entry: &DeletionJournalEntry,
) -> bool {
    if let [StagedBytes::CacheCreation { path, .. }] = entry.staged.as_slice() {
        return match operation_lock::remove_file(std::path::Path::new(path)).await {
            Ok(()) => {
                tracing::info!(
                    deletion_id = entry.deletion_id,
                    what = entry.what,
                    path,
                    "discarded a cache archive whose interrupted publication never committed"
                );
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => {
                tracing::warn!(
                    deletion_id = entry.deletion_id,
                    what = entry.what,
                    path,
                    %error,
                    "failed to discard a cache archive whose interrupted publication never \
                     committed"
                );
                false
            }
        };
    }

    let blob_key = match entry.staged.as_slice() {
        [StagedBytes::AttachmentCreation { blob_key }]
        | [StagedBytes::ArtifactCreation { blob_key }]
        | [StagedBytes::PackageFileCreation { blob_key }]
        | [StagedBytes::ReleaseAssetCreation { blob_key, .. }] => blob_key,
        _ => return false,
    };
    let key = match BlobKey::new(blob_key) {
        Ok(key) => key,
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                blob_key,
                %error,
                "a blob publication journal entry names a key this build cannot parse"
            );
            return false;
        }
    };
    match storage.delete(&key).await {
        Ok(_) => {
            tracing::info!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                blob_key,
                "discarded a blob whose interrupted publication never committed"
            );
            true
        }
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                blob_key,
                %error,
                "failed to discard a blob whose interrupted publication never \
                 committed"
            );
            false
        }
    }
}

/// The entry under `key`, or nothing when its operation has closed it since the
/// journal was listed.
async fn read_entry_if_there(
    storage: &dyn BlobStorage,
    key: &BlobKey,
) -> anyhow::Result<Option<DeletionJournalEntry>> {
    let body = match storage.get(key).await {
        Ok(body) => body,
        Err(_) if !storage.exists(key).await? => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(Some(serde_json::from_slice(&body)?))
}

/// Put every representation back where the surviving metadata expects it.
///
/// Answers whether the entry is fully accounted for. A representation that was
/// never moved (the deletion died before reaching it, or there was nothing
/// there) is accounted for and is not a restore.
///
/// Reverse order, mirroring every producer's own compensation, so a deletion
/// that staged a prefix and then a legacy file undoes the file first.
async fn restore(storage: &dyn BlobStorage, entry: &DeletionJournalEntry) -> bool {
    let mut finished = true;
    for representation in entry.staged.iter().rev() {
        match representation {
            StagedBytes::BlobPrefix { live, staged } => {
                let (Ok(live_key), Ok(staged_key)) = (BlobKey::new(live), BlobKey::new(staged))
                else {
                    tracing::warn!(
                        deletion_id = entry.deletion_id,
                        what = entry.what,
                        live,
                        staged,
                        "a deletion journal entry names a blob prefix this build cannot parse; \
                         its bytes were left staged"
                    );
                    finished = false;
                    continue;
                };
                // `move_prefix` refuses a destination that already exists, so a
                // live name something else has taken in the meantime is an
                // error here rather than a silent overwrite. That refusal is
                // the point: the operator gets both names and decides.
                match storage.move_prefix(&staged_key, &live_key).await {
                    Ok(true) => tracing::info!(
                        deletion_id = entry.deletion_id,
                        what = entry.what,
                        staged_prefix = staged,
                        live_prefix = live,
                        "restored the blob prefix of a deletion a previous run did not survive"
                    ),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            deletion_id = entry.deletion_id,
                            what = entry.what,
                            staged_prefix = staged,
                            live_prefix = live,
                            %error,
                            "failed to restore the blob prefix of an interrupted deletion — live \
                             metadata points at missing bytes until the prefix is moved back by hand"
                        );
                        finished = false;
                    }
                }
                remove_emptied_tombstone(storage, &entry.deletion_id, &staged_key).await;
            }
            StagedBytes::Path { live, staged } => {
                if !restore_path(entry, Path::new(live), Path::new(staged)).await {
                    finished = false;
                }
            }
            StagedBytes::RepositoryCreation { .. } => {
                tracing::warn!(
                    deletion_id = entry.deletion_id,
                    what = entry.what,
                    "repository creation payload appeared in a restore disposition"
                );
                finished = false;
            }
            StagedBytes::AttachmentCreation { .. }
            | StagedBytes::ArtifactCreation { .. }
            | StagedBytes::CacheCreation { .. }
            | StagedBytes::PackageFileCreation { .. }
            | StagedBytes::ReleaseAssetCreation { .. } => {
                tracing::warn!(
                    deletion_id = entry.deletion_id,
                    what = entry.what,
                    "blob creation payload appeared in a restore disposition"
                );
                finished = false;
            }
        }
    }
    finished
}

async fn restore_path(entry: &DeletionJournalEntry, live: &Path, staged: &Path) -> bool {
    match tokio::fs::symlink_metadata(staged).await {
        // Never moved, or already put back.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            remove_emptied_staging(staged).await;
            return true;
        }
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                staged_at = %staged.display(),
                %error,
                "failed to stat the staged bytes of an interrupted deletion"
            );
            return false;
        }
        Ok(_) => {}
    }

    // `rename` replaces a destination file without a word, so the check is what
    // stands between this pass and whatever took the live name since. A rename
    // is not atomic against a concurrent creator either, but nobody creates
    // anything there meanwhile: a repository's address is taken for as long as
    // its row is, and every other name here is private to one operation.
    match tokio::fs::symlink_metadata(live).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                belongs_at = %live.display(),
                %error,
                "failed to stat the live name of an interrupted deletion"
            );
            return false;
        }
        Ok(_) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                staged_at = %staged.display(),
                belongs_at = %live.display(),
                "refused to restore the bytes of an interrupted deletion: something else already \
                 holds the live name, so the two have to be reconciled by hand"
            );
            return false;
        }
    }

    // The producer creates the destination's parent before its own rename, and
    // this is the same step in reverse. It matters for a move rather than a
    // deletion: a transfer's source directory can be the last thing a namespace
    // held, and `rename` into a parent that is no longer there fails with a
    // `NotFound` that reads as if the bytes were the missing half.
    if let Some(parent) = live.parent() {
        if let Err(error) = tokio::fs::create_dir_all(parent).await {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                staged_at = %staged.display(),
                belongs_at = %live.display(),
                %error,
                "failed to recreate the directory an interrupted operation's bytes belong in"
            );
            return false;
        }
    }

    if let Err(error) = operation_lock::rename(staged, live).await {
        tracing::warn!(
            deletion_id = entry.deletion_id,
            what = entry.what,
            staged_at = %staged.display(),
            belongs_at = %live.display(),
            %error,
            "failed to restore the bytes of an interrupted deletion — live metadata points at \
             missing bytes until they are moved back by hand"
        );
        return false;
    }
    remove_emptied_staging(staged).await;
    tracing::info!(
        deletion_id = entry.deletion_id,
        what = entry.what,
        staged_at = %staged.display(),
        belongs_at = %live.display(),
        "restored the bytes of a deletion a previous run did not survive"
    );
    true
}

/// Where the bytes of a repository being deleted are kept, as
/// `<repository>/<deletion>/<what they are>`.
const REPOSITORY_STAGING: &str = "_deleted/repositories";

/// Remove the directories of repository deletions that hold nothing and have not
/// been touched for `older_than`. Older versions left them, and no journal entry
/// names them. One that cannot be read or removed is only listed to the operator
/// for longer.
async fn remove_abandoned_stagings(repo_root: &Path, older_than: Duration) {
    for root in [repo_root.to_path_buf(), repo_root.join("_oci_uploads")] {
        let staging = root.join(REPOSITORY_STAGING);
        let abandoned =
            tokio::task::spawn_blocking(move || remove_empty_stagings(&staging, older_than)).await;
        for deletion in abandoned.unwrap_or_default() {
            tracing::info!(path = %deletion.display(), "removed the empty directory of a deletion");
            remove_emptied_staging(&deletion).await;
        }
    }
}

/// Remove what [`remove_abandoned_stagings`] is after, and name it.
fn remove_empty_stagings(staging: &Path, older_than: Duration) -> Vec<PathBuf> {
    let directories = |of: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(of)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect()
    };
    directories(staging)
        .into_iter()
        .flat_map(|repository| directories(&repository))
        .filter(|deletion| {
            let mut tree = Vec::new();
            matches!(empty_tree(deletion, older_than, &mut tree), Ok(true))
                && tree
                    .iter()
                    .all(|directory| std::fs::remove_dir(directory).is_ok())
        })
        .collect()
}

/// Whether there are only directories below `directory`, each untouched for
/// `older_than`. Collects them, the innermost first.
fn empty_tree(
    directory: &Path,
    older_than: Duration,
    tree: &mut Vec<PathBuf>,
) -> std::io::Result<bool> {
    if !is_older_than(directory.metadata()?.modified()?.into(), older_than) {
        return Ok(false);
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || !empty_tree(&entry.path(), older_than, tree)? {
            return Ok(false);
        }
    }
    tree.push(directory.to_path_buf());
    Ok(true)
}

/// Remove the directories that `vacated`, bytes of a deleted repository, was the
/// last thing in. An empty one named by a deletion is listed to the operator as
/// bytes that deletion left behind.
///
/// Only one operation at a time works on a repository, so nothing is being put
/// into them meanwhile. A path anywhere else is left alone.
pub(crate) async fn remove_emptied_staging(vacated: &Path) {
    let parents = || vacated.ancestors().skip(1);
    let Some(depth) = parents().position(|parent| parent.ends_with(REPOSITORY_STAGING)) else {
        return;
    };
    for directory in parents().take(depth) {
        match tokio::fs::remove_dir(directory).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::debug!(
                    path = %directory.display(),
                    %error,
                    "left a deletion staging directory in place; it is not empty unless the error \
                     says otherwise"
                );
                return;
            }
        }
    }
}

/// Destroy the tombstone of a deletion whose metadata is already gone.
///
/// Only ever reached with a commit marker in hand — the marker is what says no
/// row names these bytes any more.
async fn destroy(storage: &dyn BlobStorage, entry: &DeletionJournalEntry) -> bool {
    let mut finished = true;
    for representation in &entry.staged {
        match representation {
            StagedBytes::BlobPrefix { live, staged } => {
                finished &= destroy_added_meanwhile(storage, entry, live).await;
                let Ok(staged_key) = BlobKey::new(staged) else {
                    tracing::warn!(
                        deletion_id = entry.deletion_id,
                        what = entry.what,
                        staged,
                        "a deletion journal entry names a staged blob prefix this build cannot \
                         parse; it was left in place"
                    );
                    finished = false;
                    continue;
                };
                match storage.delete_prefix(&staged_key).await {
                    Ok(true) => tracing::info!(
                        deletion_id = entry.deletion_id,
                        what = entry.what,
                        staged_prefix = staged,
                        "destroyed the tombstone of a committed deletion a previous run did not \
                         finish"
                    ),
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(
                            deletion_id = entry.deletion_id,
                            what = entry.what,
                            staged_prefix = staged,
                            %error,
                            "failed to destroy the tombstone of a committed deletion; it still \
                             occupies space no metadata accounts for"
                        );
                        finished = false;
                    }
                }
                remove_emptied_tombstone(storage, &entry.deletion_id, &staged_key).await;
            }
            StagedBytes::Path { staged, .. } => {
                if !destroy_path(entry, Path::new(staged)).await {
                    finished = false;
                }
            }
            StagedBytes::RepositoryCreation { .. } => {
                tracing::warn!(
                    deletion_id = entry.deletion_id,
                    what = entry.what,
                    "repository creation payload appeared in a deletion disposition"
                );
                finished = false;
            }
            StagedBytes::AttachmentCreation { .. }
            | StagedBytes::ArtifactCreation { .. }
            | StagedBytes::CacheCreation { .. }
            | StagedBytes::PackageFileCreation { .. }
            | StagedBytes::ReleaseAssetCreation { .. } => {
                tracing::warn!(
                    deletion_id = entry.deletion_id,
                    what = entry.what,
                    "blob creation payload appeared in a deletion disposition"
                );
                finished = false;
            }
        }
    }
    finished
}

/// Delete what an upload put at `live` while the deletion of a release was under
/// way. Its row went with the release.
///
/// Only there is the name made of the id of the deleted row, which nobody gets
/// again. A repository or a package version of the same name can be back.
async fn destroy_added_meanwhile(
    storage: &dyn BlobStorage,
    entry: &DeletionJournalEntry,
    live: &str,
) -> bool {
    let is_named_by_its_row = matches!(
        entry.row,
        Some(DeletedRow::Release(_) | DeletedRow::ReleaseAsset(_))
    );
    // One that cannot be parsed is reported with the staged name beside it.
    let (true, Ok(live)) = (is_named_by_its_row, BlobKey::new(live)) else {
        return true;
    };
    match storage.delete_prefix(&live).await {
        Ok(true) => tracing::info!(
            deletion_id = entry.deletion_id,
            what = entry.what,
            live_prefix = %live,
            "deleted the files that were added while their release was being deleted"
        ),
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                live_prefix = %live,
                %error,
                "failed to delete the files that were added while their release was being deleted; \
                 they still occupy space no metadata accounts for"
            );
            return false;
        }
    }
    true
}

/// Remove the directory behind `key` if nothing is left in it.
///
/// Returns whether it is gone. Only a local backend has directories at all, and
/// a directory that still holds something is the ordinary answer, not a fault:
/// `remove_dir` never takes anything with it.
pub(crate) async fn remove_empty_directory(storage: &dyn BlobStorage, key: &BlobKey) -> bool {
    let Some(path) = storage.local_path(key) else {
        return false;
    };
    match tokio::fs::remove_dir(&path).await {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Drop the directory a deletion parked its objects in, once a recovery pass
/// has moved or destroyed the last of them.
///
/// A deletion that parks several objects gives them one directory named after
/// itself. The inventory of leftover deletions reads that name, so an empty one
/// would be reported to the operator as bytes still waiting for a decision.
async fn remove_emptied_tombstone(storage: &dyn BlobStorage, deletion_id: &str, staged: &BlobKey) {
    let Some((parent, _)) = staged.as_str().rsplit_once('/') else {
        return;
    };
    if parent.rsplit('/').next() != Some(deletion_id) {
        return;
    }
    if let Ok(parent) = BlobKey::new(parent) {
        remove_empty_directory(storage, &parent).await;
    }
}

async fn destroy_path(entry: &DeletionJournalEntry, staged: &Path) -> bool {
    let metadata = match tokio::fs::symlink_metadata(staged).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            remove_emptied_staging(staged).await;
            return true;
        }
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                staged_at = %staged.display(),
                %error,
                "failed to stat the tombstone of a committed deletion"
            );
            return false;
        }
    };

    // A symlink is neither followed nor removed, the same refusal the staging
    // sweep makes: nothing here creates one, so its presence means something
    // this pass does not understand put it there.
    let removed = if metadata.is_dir() {
        operation_lock::remove_dir_all(staged).await
    } else if metadata.is_file() {
        operation_lock::remove_file(staged).await
    } else {
        tracing::warn!(
            deletion_id = entry.deletion_id,
            what = entry.what,
            staged_at = %staged.display(),
            "refused to destroy a deletion tombstone that is neither a file nor a directory"
        );
        return false;
    };
    match removed {
        Ok(()) => {
            remove_emptied_staging(staged).await;
            tracing::info!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                staged_at = %staged.display(),
                "destroyed the tombstone of a committed deletion a previous run did not finish"
            );
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(
                deletion_id = entry.deletion_id,
                what = entry.what,
                staged_at = %staged.display(),
                %error,
                "failed to destroy the tombstone of a committed deletion; it still occupies space \
                 no metadata accounts for"
            );
            false
        }
    }
}

/// Drop commit markers whose journal entry is already gone.
///
/// A marker outlives its entry when [`close`] is interrupted between the two
/// deletes. It is inert — nothing reads a marker without an entry — but it is
/// also a key that would accumulate one per interrupted cleanup forever.
async fn discard_orphan_markers(storage: &dyn BlobStorage, older_than: Duration) -> usize {
    let Ok(prefix) = BlobKey::from_segments([DELETED, COMMITTED]) else {
        return 0;
    };
    let markers = match storage.list(Some(&prefix)).await {
        Ok(markers) => markers,
        Err(error) => {
            tracing::warn!(%error, "failed to read the deletion commit markers");
            return 1;
        }
    };

    let mut failed = 0;
    for marker in markers {
        // Young markers belong to a deletion that may still be running its
        // cleanup in another process; the age bound is the same one the entries
        // above are held to.
        let old_enough = marker
            .modified
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= older_than);
        if !old_enough {
            continue;
        }
        let Some(deletion_id) = marker.key.as_str().rsplit('/').next() else {
            continue;
        };
        let Ok(entry_key) = journal_key(deletion_id) else {
            continue;
        };
        match storage.exists(&entry_key).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(deletion_id, %error, "failed to look up a deletion journal entry");
                failed += 1;
                continue;
            }
        }
        if let Err(error) = storage.delete(&marker.key).await {
            tracing::warn!(
                deletion_id,
                %error,
                "failed to drop the commit marker of a deletion whose journal entry is already gone"
            );
            failed += 1;
        }
    }
    failed
}

/// Where the local backend keeps one key, for a caller that has to reach it as
/// a path rather than through the trait.
///
/// Test-only, and used by the fixtures that fake an interrupted deletion.
#[cfg(test)]
fn local_key_path(root: &Path, key: &BlobKey) -> std::path::PathBuf {
    let mut path = root.to_path_buf();
    for segment in key.as_str().split('/') {
        path.push(segment);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob_storage::BlobMetadata;
    use futures::future::BoxFuture;
    use sea_orm::ActiveValue::Set;
    use std::io::Write;

    fn storage(root: &Path) -> LocalBlobStorage {
        LocalBlobStorage::new(root.to_path_buf())
    }

    /// A portable-backend stand-in: it exposes only the object API and
    /// deliberately leaves `local_path` at the trait's `None` default.
    struct OpaqueStorage(LocalBlobStorage);

    impl OpaqueStorage {
        fn new(root: &Path) -> Self {
            Self(storage(root))
        }
    }

    impl BlobStorage for OpaqueStorage {
        fn backend_name(&self) -> &'static str {
            "opaque-test"
        }

        fn put<'a>(
            &'a self,
            key: &'a BlobKey,
            data: &'a [u8],
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            self.0.put(key, data)
        }

        fn put_file<'a>(
            &'a self,
            key: &'a BlobKey,
            source: &'a Path,
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            self.0.put_file(key, source)
        }

        fn get<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<Vec<u8>>> {
            self.0.get(key)
        }

        fn metadata<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<BlobMetadata>> {
            self.0.metadata(key)
        }

        fn exists<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<bool>> {
            self.0.exists(key)
        }

        fn delete<'a>(
            &'a self,
            key: &'a BlobKey,
        ) -> BoxFuture<'a, crate::blob_storage::Result<bool>> {
            self.0.delete(key)
        }

        fn list<'a>(
            &'a self,
            prefix: Option<&'a BlobKey>,
        ) -> BoxFuture<'a, crate::blob_storage::Result<Vec<BlobMetadata>>> {
            self.0.list(prefix)
        }
    }

    fn write_file(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
    }

    /// Age a journal entry past the bound without waiting for it.
    ///
    /// The timestamp the pass reads is the one in the body, so an "interrupted
    /// an hour ago" deletion is faked by writing the body, not by touching
    /// mtimes — which is also what makes the fixture independent of the
    /// filesystem's timestamp granularity.
    async fn open_aged(
        storage: &dyn BlobStorage,
        deletion_id: &str,
        what: &str,
        staged: Vec<StagedBytes>,
        age: Duration,
    ) {
        open_aged_with(
            storage,
            deletion_id,
            what,
            staged,
            age,
            Disposition::Destroy,
        )
        .await
    }

    async fn open_aged_with(
        storage: &dyn BlobStorage,
        deletion_id: &str,
        what: &str,
        staged: Vec<StagedBytes>,
        age: Duration,
        disposition: Disposition,
    ) {
        let entry = DeletionJournalEntry {
            deletion_id: deletion_id.to_string(),
            what: what.to_string(),
            staged_at: Utc::now() - chrono::Duration::from_std(age).unwrap(),
            staged,
            disposition,
            repo_id: None,
            locked: false,
            server: None,
            row: None,
        };
        storage
            .put(
                &journal_key(deletion_id).unwrap(),
                &serde_json::to_vec(&entry).unwrap(),
            )
            .await
            .unwrap();
    }

    const AN_HOUR_AND_A_HALF: Duration = Duration::from_secs(90 * 60);

    /// An entry says that its operation holds the lock of its repository, and
    /// whoever finds that lock free takes the operation for dead. No other lock
    /// speaks for it, and none that is taken inside it takes it away.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_entry_goes_by_the_lock_of_its_own_repository() {
        let root = tempfile::tempdir().unwrap();
        let locks = root.path().join("locks");
        std::fs::create_dir(&locks).unwrap();
        let storage = storage(root.path());
        let declared = async |id: &'static str| {
            open_repository_deletion(&storage, id, 7, Vec::new())
                .await
                .unwrap();
            let entry = read_entry_if_there(&storage, &journal_key(id).unwrap()).await;
            entry.unwrap().unwrap().locked
        };
        assert!(!declared("none").await);

        let repository = operation_lock::take(&locks, Subject::Repository(7))
            .await
            .unwrap();
        let inside = async {
            assert!(declared("its-own").await);
            operation_lock::faults::refuse_once(&locks, libc::EOPNOTSUPP);
            let objects = operation_lock::share(&locks, Subject::Objects(7))
                .await
                .unwrap();
            assert!(objects.scope(declared("one-without-a-file-inside")).await);
        };
        repository.scope(inside).await;

        let another = operation_lock::take(&locks, Subject::Repository(8))
            .await
            .unwrap();
        assert!(!another.scope(declared("that-of-another")).await);
    }

    #[tokio::test]
    async fn a_deletion_killed_before_its_commit_gets_its_bytes_back() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());

        // The state a `SIGKILL` between the rename and the metadata delete
        // leaves: the row is still live and still points at `live`, and the
        // bytes are beside it under a name only the journal records.
        let live = root.path().join("_ci_cache/7/archive.tar.zst");
        let staged = root.path().join("_ci_cache/7/archive.tar.zst.deleted-abc");
        write_file(&staged, "cache bytes");
        open_aged(
            &storage,
            "0123456789abcdef0123456789abcdef",
            "CI cache archive",
            vec![StagedBytes::path(&live, &staged).unwrap()],
            AN_HOUR_AND_A_HALF,
        )
        .await;

        let report = recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

        assert_eq!(
            report,
            RecoveryReport {
                restored: 1,
                ..RecoveryReport::default()
            },
            "an uncommitted deletion must be restored, not destroyed"
        );
        assert_eq!(
            std::fs::read_to_string(&live).unwrap(),
            "cache bytes",
            "the live name the surviving row points at must hold the bytes again"
        );
        assert!(!staged.exists(), "the tombstone must not be left behind");
        assert!(
            !local_key_path(
                root.path(),
                &journal_key("0123456789abcdef0123456789abcdef").unwrap()
            )
            .exists(),
            "a finished deletion must not leave its journal entry"
        );
    }

    #[tokio::test]
    async fn a_deletion_killed_after_its_commit_loses_its_bytes() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());

        // The other side of the same kill: the metadata is already gone, so no
        // row names these bytes and putting them back would be a leak.
        let live = root.path().join("_artifacts/jobs/9/build.log");
        let staged = root.path().join("_artifacts/jobs/9/build.log.deleted-abc");
        write_file(&staged, "artifact bytes");
        open_aged(
            &storage,
            "fedcba9876543210fedcba9876543210",
            "legacy CI artifact",
            vec![StagedBytes::path(&live, &staged).unwrap()],
            AN_HOUR_AND_A_HALF,
        )
        .await;
        mark_committed(&storage, "fedcba9876543210fedcba9876543210")
            .await
            .unwrap();

        let report = recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

        assert_eq!(
            report,
            RecoveryReport {
                destroyed: 1,
                ..RecoveryReport::default()
            },
            "a committed deletion must be finished, not undone"
        );
        assert!(!staged.exists(), "the tombstone must be destroyed");
        assert!(
            !live.exists(),
            "bytes whose metadata is gone must not reappear under a live name"
        );
        assert!(
            !local_key_path(
                root.path(),
                &committed_key("fedcba9876543210fedcba9876543210").unwrap()
            )
            .exists(),
            "a finished deletion must not leave its commit marker"
        );
    }

    /// A package deletion parks each file below one directory of its own. A pass
    /// that finishes or undoes it must not leave that directory for the
    /// inventory of leftover deletions to report.
    #[tokio::test]
    async fn a_deletion_of_several_objects_leaves_no_empty_directory() {
        const ID: &str = "abababababababababababababababab";
        for committed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let storage = storage(root.path());
            let parked = format!("_deleted/package-deletions/alice/demo/rubygems/foo/1.0.0/{ID}");
            let live = "packages/alice/demo/rubygems/foo/1.0.0/objects";
            let mut pairs = Vec::new();
            for object in ["0", "1"] {
                let staged = BlobKey::new(format!("{parked}/{object}")).unwrap();
                storage
                    .put(&BlobKey::new(format!("{staged}/foo.gem")).unwrap(), b"gem")
                    .await
                    .unwrap();
                let live = BlobKey::new(format!("{live}/{object}")).unwrap();
                pairs.push(StagedBytes::blob_prefix(&live, &staged));
            }
            open_aged(&storage, ID, "package version", pairs, AN_HOUR_AND_A_HALF).await;
            if committed {
                mark_committed(&storage, ID).await.unwrap();
            }

            recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

            for object in ["0", "1"] {
                assert_eq!(
                    root.path().join(live).join(object).join("foo.gem").exists(),
                    !committed,
                    "object {object}, committed: {committed}"
                );
            }
            assert!(
                !root.path().join(&parked).exists(),
                "the emptied tombstone is still there, committed: {committed}"
            );
        }
    }

    /// The directories a repository deletion moved, as opposed to its blobs.
    #[tokio::test]
    async fn a_settled_deletion_leaves_no_empty_staging_directory() {
        for commits in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let storage = storage(root.path());
            let deletion_id = "33333333333333333333333333333333";
            let staging = root
                .path()
                .join("_oci_uploads/_deleted/repositories/7")
                .join(deletion_id);
            let live = root.path().join("_oci_uploads/oci-uploads/alice/demo");
            let staged = staging.join("oci-uploads");
            write_file(&staged.join("session"), "layer bytes");
            open_aged(
                &storage,
                deletion_id,
                "registry uploads",
                vec![StagedBytes::path(&live, &staged).unwrap()],
                AN_HOUR_AND_A_HALF,
            )
            .await;
            if commits {
                mark_committed(&storage, deletion_id).await.unwrap();
            }

            let report =
                recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

            assert_eq!(report.failed, 0, "commits: {commits}, {report:?}");
            assert_eq!(live.exists(), !commits, "{report:?}");
            assert!(
                !staging.exists(),
                "commits: {commits}: an empty staging directory stayed"
            );
        }
    }

    #[tokio::test]
    async fn a_blob_prefix_travels_both_ways() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());

        let live = BlobKey::new("packages/alice/demo/generic/sample/1.0.0").unwrap();
        let staged =
            BlobKey::new("_deleted/package-deletions/alice/demo/generic/sample/1.0.0/aaa").unwrap();
        storage
            .put(
                &BlobKey::new(format!("{staged}/sample.tgz")).unwrap(),
                b"package bytes",
            )
            .await
            .unwrap();
        open_aged(
            &storage,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "package version",
            vec![StagedBytes::blob_prefix(&live, &staged)],
            AN_HOUR_AND_A_HALF,
        )
        .await;

        let report = recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

        assert_eq!(report.restored, 1, "{report:?}");
        assert_eq!(
            storage
                .get(&BlobKey::new("packages/alice/demo/generic/sample/1.0.0/sample.tgz").unwrap())
                .await
                .unwrap(),
            b"package bytes",
            "the surviving version must reach its objects under the live prefix again"
        );
    }

    #[tokio::test]
    async fn a_deletion_still_in_flight_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());

        let live = root.path().join("_ci_cache/7/archive.tar.zst");
        let staged = root.path().join("_ci_cache/7/archive.tar.zst.deleted-abc");
        write_file(&staged, "cache bytes");
        // Written now, so it belongs to a deletion that may still be running in
        // another process.
        open(
            &storage,
            "11111111111111111111111111111111",
            "CI cache archive",
            vec![StagedBytes::path(&live, &staged).unwrap()],
        )
        .await
        .unwrap();

        let report = recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

        assert_eq!(
            report,
            RecoveryReport {
                retained: 1,
                ..RecoveryReport::default()
            },
            "a fresh journal entry must not be acted on"
        );
        assert!(
            staged.exists() && !live.exists(),
            "a deletion in flight must be left exactly as its own process left it"
        );
    }

    #[tokio::test]
    async fn an_entry_that_does_not_parse_is_reported_and_not_guessed_about() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());

        let staged = root.path().join("_ci_cache/7/archive.tar.zst.deleted-abc");
        write_file(&staged, "cache bytes");
        storage
            .put(
                &journal_key("22222222222222222222222222222222").unwrap(),
                b"not a journal entry",
            )
            .await
            .unwrap();

        let report = recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

        assert_eq!(
            report,
            RecoveryReport {
                failed: 1,
                ..RecoveryReport::default()
            },
            "an unreadable entry is a reported failure, never a decision"
        );
        assert!(
            staged.exists(),
            "bytes named by an entry the pass cannot read must be left where they are"
        );
    }

    #[tokio::test]
    async fn a_live_name_something_else_holds_is_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());

        let live = root.path().join("_ci_cache/7/archive.tar.zst");
        let staged = root.path().join("_ci_cache/7/archive.tar.zst.deleted-abc");
        write_file(&staged, "old bytes");
        write_file(&live, "bytes written since");
        open_aged(
            &storage,
            "33333333333333333333333333333333",
            "CI cache archive",
            vec![StagedBytes::path(&live, &staged).unwrap()],
            AN_HOUR_AND_A_HALF,
        )
        .await;

        let report = recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

        assert_eq!(report.failed, 1, "{report:?}");
        assert_eq!(
            std::fs::read_to_string(&live).unwrap(),
            "bytes written since",
            "restoring must never replace whatever took the live name"
        );
        assert!(
            staged.exists(),
            "the tombstone stays until an operator reconciles the two"
        );
    }

    /// card_2c447a670cb5: a transfer moved the bytes and the row moved with
    /// them. The marker means the opposite of what it means for a deletion —
    /// destroying here would destroy the storage of a perfectly live
    /// repository under its new owner.
    #[tokio::test]
    async fn a_committed_move_keeps_its_bytes_where_the_new_row_names_them() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());

        let source = root.path().join("alice/demo.git");
        let destination = root.path().join("bob/demo.git");
        write_file(&destination.join("HEAD"), "ref: refs/heads/main");
        open_aged_with(
            &storage,
            "44444444444444444444444444444444",
            "repository transfer",
            vec![StagedBytes::path(&source, &destination).unwrap()],
            AN_HOUR_AND_A_HALF,
            Disposition::Keep,
        )
        .await;
        mark_committed(&storage, "44444444444444444444444444444444")
            .await
            .unwrap();

        let report = recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, None).await;

        assert_eq!(
            report,
            RecoveryReport {
                kept: 1,
                ..RecoveryReport::default()
            },
            "a committed move must be left alone, not destroyed and not undone"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join("HEAD")).unwrap(),
            "ref: refs/heads/main",
            "the bytes the committed row now names must still be there"
        );
        assert!(
            !source.exists(),
            "a committed move must not put its bytes back under the name it left"
        );
        assert!(
            !local_key_path(
                root.path(),
                &journal_key("44444444444444444444444444444444").unwrap()
            )
            .exists(),
            "a finished move must not leave its journal entry"
        );
    }

    /// The other side of the same kill: the row never moved, so the bytes have
    /// to come back to the name it still points at. The entry carries no
    /// repository id, the way an earlier build wrote it, so it is the two
    /// addresses that are asked about.
    #[tokio::test]
    async fn an_uncommitted_move_puts_its_bytes_back_under_the_source() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, owner_id) = repository_db().await;
        let now = Utc::now();
        rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                owner_id: Set(owner_id),
                name: Set("demo".to_string()),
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

        let source = root.path().join("creation-recovery/demo.git");
        let destination = root.path().join("bob/demo.git");
        write_file(&destination.join("HEAD"), "ref: refs/heads/main");
        open_aged_with(
            &storage,
            "55555555555555555555555555555555",
            "repository transfer",
            vec![StagedBytes::path(&source, &destination).unwrap()],
            AN_HOUR_AND_A_HALF,
            Disposition::Keep,
        )
        .await;

        let report =
            recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, Some(&db)).await;

        assert_eq!(
            report,
            RecoveryReport {
                restored: 1,
                ..RecoveryReport::default()
            },
            "a move whose metadata never committed must be undone"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("HEAD")).unwrap(),
            "ref: refs/heads/main",
            "the source name the surviving row still points at must hold the bytes again"
        );
        assert!(
            !destination.exists(),
            "a move that was undone must not leave a copy at the destination"
        );
    }

    /// W14L-R2: the git of a server that was killed can still be at the clone of a
    /// mirror. Nothing of an entry that names the clone is touched then, and the
    /// next pass finds it as it was.
    #[tokio::test]
    async fn a_clone_that_a_git_is_still_at_is_left_for_the_next_pass() {
        const ID: &str = "0123456789abcdef0123456789abcdef";
        for (what, repo_id, committed) in [
            ("mirror clone directory", None, false),
            ("mirror clone directory", None, true),
            (REPOSITORY, Some(7), true),
        ] {
            let at = format!("{what}, committed: {committed}");
            let (db, _) = repository_db().await;
            let root = tempfile::tempdir().unwrap();
            let storage = storage(root.path());
            // Of a repository called like the clone of another mirror.
            let lfs = root.path().join("_lfs/alice/8.mirror");
            let lfs_staged = root.path().join("_lfs/alice/8.mirror.deleted-abc");
            let live = root.path().join("7.mirror");
            let staged = root.path().join("7.mirror.deleted-7-abc");
            write_file(&staged.join("HEAD"), "ref: refs/heads/main");
            let mut bytes = vec![StagedBytes::path(&live, &staged).unwrap()];
            if repo_id.is_some() {
                write_file(&lfs_staged.join("object"), "bytes");
                bytes.insert(0, StagedBytes::path(&lfs, &lfs_staged).unwrap());
            }
            let entry = DeletionJournalEntry {
                deletion_id: ID.to_string(),
                what: what.to_string(),
                staged_at: Utc::now() - chrono::Duration::hours(2),
                staged: bytes,
                disposition: Disposition::Destroy,
                repo_id,
                locked: repo_id.is_some(),
                server: None,
                row: None,
            };
            write_entry(&storage, &entry).await.unwrap();
            if committed {
                mark_committed(&storage, ID).await.unwrap();
            }
            let git = operation_lock::take(root.path(), Subject::MirrorClone(7))
                .await
                .unwrap();

            for bound in [Duration::ZERO, INTERRUPTED_DELETION_AGE] {
                let report = recover_interrupted_storage_at(&db, root.path(), bound).await;
                let left_alone = RecoveryReport {
                    retained: 1,
                    ..RecoveryReport::default()
                };
                assert_eq!(report, left_alone, "{at}");
                assert!(staged.join("HEAD").exists() && !live.exists(), "{at}");
                assert_eq!(lfs_staged.exists(), repo_id.is_some(), "{at}");
                assert_eq!(journalled_deletion_ids(&storage).await.unwrap().len(), 1);
            }

            drop(git);
            let report = recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;
            assert_eq!(
                (report.restored, report.destroyed),
                if committed { (0, 1) } else { (1, 0) },
                "{at}: {report:?}"
            );
            assert_eq!(live.join("HEAD").exists(), !committed, "{at}");
            assert!(!staged.exists() && !lfs_staged.exists(), "{at}");
        }
    }

    async fn repository_db() -> (rg_db::DatabaseConnection, i64) {
        let db = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            "creation-recovery",
            "creation-recovery@example.invalid",
            "",
            "Creation Recovery",
        )
        .await
        .unwrap();
        (db, owner.id)
    }

    /// The exact crash window from card_5f5f349e92ec: intent is durable and
    /// the final blob is visible, but no attachment row was committed. The
    /// storage intentionally has no `local_path`, so recovery cannot quietly
    /// depend on filesystem access instead of the backend-neutral object API.
    #[tokio::test]
    async fn an_interrupted_attachment_publication_without_a_row_discards_its_blob() {
        let root = tempfile::tempdir().unwrap();
        let storage = OpaqueStorage::new(root.path());
        let (db, _) = repository_db().await;
        let key = BlobKey::new("attachments/7/11111111-1111-4111-8111-111111111111/evidence.txt")
            .unwrap();
        open_aged_with(
            &storage,
            "88888888888888888888888888888888",
            "attachment publication",
            vec![StagedBytes::attachment_creation(&key)],
            AN_HOUR_AND_A_HALF,
            Disposition::AttachmentCreation,
        )
        .await;
        storage.put(&key, b"unowned attachment").await.unwrap();

        let report =
            recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, Some(&db)).await;

        assert_eq!(
            report,
            RecoveryReport {
                discarded_publications: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(
            !storage.exists(&key).await.unwrap(),
            "a final blob with no owning attachment row must not survive forever"
        );
        assert!(
            storage
                .list(Some(&BlobKey::from_segments([DELETED, JOURNAL]).unwrap()))
                .await
                .unwrap()
                .is_empty(),
            "a recovered attachment publication must not leave its intent behind"
        );
    }

    /// Entries of another server, written this very second: how old they are says
    /// nothing, and whether that server lives says everything. When it does not,
    /// an upload without a row is discarded, and a deletion whose row is gone is
    /// finished.
    #[tokio::test]
    async fn what_another_server_began_waits_until_that_server_is_gone() {
        const OTHER: i64 = 0x0123_4567_89ab_cdef;
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, _) = repository_db().await;
        let uploaded = BlobKey::new("attachments/7/upload/evidence.txt").unwrap();
        let live = BlobKey::new("artifacts/jobs/7/report.zip").unwrap();
        let staged = BlobKey::new("_deleted/artifact-deletions/1/aside").unwrap();
        storage.put(&uploaded, b"an upload").await.unwrap();
        storage.put(&staged, b"a deletion").await.unwrap();
        for (deletion_id, disposition, bytes, row) in [
            (
                "11111111111111111111111111111111",
                Disposition::AttachmentCreation,
                StagedBytes::attachment_creation(&uploaded),
                None,
            ),
            (
                "22222222222222222222222222222222",
                Disposition::Destroy,
                StagedBytes::blob_prefix(&live, &staged),
                Some(DeletedRow::Artifact(1)),
            ),
        ] {
            let entry = DeletionJournalEntry {
                deletion_id: deletion_id.to_string(),
                what: "work of another server".to_string(),
                staged_at: Utc::now(),
                staged: vec![bytes],
                disposition,
                repo_id: None,
                locked: false,
                server: Some(OTHER),
                row,
            };
            write_entry(&storage, &entry).await.unwrap();
        }

        let running = operation_lock::attempt(root.path(), Subject::Server(OTHER))
            .await
            .unwrap()
            .expect("nobody else has this number");
        let report = RecoveryWatch::default().pass(&db, root.path()).await;
        assert_eq!(
            report,
            RecoveryReport {
                retained: 2,
                ..RecoveryReport::default()
            }
        );
        assert!(storage.exists(&uploaded).await.unwrap());
        assert!(storage.exists(&staged).await.unwrap());

        drop(running);
        let report = RecoveryWatch::default().pass(&db, root.path()).await;
        assert_eq!(
            report,
            RecoveryReport {
                discarded_publications: 1,
                destroyed: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(!storage.exists(&uploaded).await.unwrap());
        assert!(!storage.exists(&staged).await.unwrap());
        assert!(!storage.exists(&live).await.unwrap());
        assert!(journalled_deletion_ids(&storage).await.unwrap().is_empty());
        assert!(
            crate::lease::announced_servers(root.path())
                .await
                .unwrap()
                .is_empty(),
            "no entry names the server any more, and its file stayed"
        );
    }

    /// The DB read is the destructive-action guard, not the marker. Removing
    /// or inverting `exists_by_blob_key` makes this test delete both live blobs.
    #[tokio::test]
    async fn live_attachment_rows_protect_blobs_with_or_without_a_commit_marker() {
        let root = tempfile::tempdir().unwrap();
        let storage = OpaqueStorage::new(root.path());
        let (db, owner_id) = repository_db().await;
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                owner_id: Set(owner_id),
                name: Set("attachment-recovery".to_string()),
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
        let mut keys = Vec::new();

        for (suffix, committed) in [("aaaaaaaa", false), ("bbbbbbbb", true)] {
            let uuid = format!("{suffix}-1111-4111-8111-111111111111");
            let key = BlobKey::from_segments([
                "attachments",
                repo.id.to_string().as_str(),
                uuid.as_str(),
                "evidence.txt",
            ])
            .unwrap();
            let publication_id = format!("{suffix}{suffix}{suffix}{suffix}");
            open_aged_with(
                &storage,
                &publication_id,
                "attachment publication",
                vec![StagedBytes::attachment_creation(&key)],
                AN_HOUR_AND_A_HALF,
                Disposition::AttachmentCreation,
            )
            .await;
            storage.put(&key, b"live attachment").await.unwrap();
            rg_db::ops::attachment_ops::create(
                &db,
                rg_db::entities::attachment::ActiveModel {
                    uuid: Set(uuid),
                    repo_id: Set(repo.id),
                    uploader_id: Set(Some(owner_id)),
                    issue_id: Set(None),
                    pull_request_id: Set(None),
                    issue_comment_id: Set(None),
                    review_comment_id: Set(None),
                    filename: Set("evidence.txt".to_string()),
                    blob_key: Set(key.to_string()),
                    content_type: Set("text/plain".to_string()),
                    size: Set(15),
                    download_count: Set(0),
                    created_at: Set(now),
                    sha256: Set(None),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            if committed {
                mark_committed(&storage, &publication_id).await.unwrap();
            }
            keys.push(key);
        }

        let report =
            recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, Some(&db)).await;

        assert_eq!(
            report,
            RecoveryReport {
                kept: 2,
                ..RecoveryReport::default()
            }
        );
        for key in keys {
            assert!(
                storage.exists(&key).await.unwrap(),
                "a live attachment row must protect {key} regardless of marker state"
            );
        }
    }

    /// The artifact variant of the same crash window: the final UUID blob is
    /// visible, but the process died before `artifacts.file_path` was durable.
    #[tokio::test]
    async fn an_interrupted_artifact_publication_without_a_row_discards_its_blob() {
        let root = tempfile::tempdir().unwrap();
        let storage = OpaqueStorage::new(root.path());
        let (db, _) = repository_db().await;
        let key = BlobKey::new("artifacts/jobs/42/11111111-1111-4111-8111-111111111111-report.tar")
            .unwrap();
        open_aged_with(
            &storage,
            "99999999999999999999999999999999",
            "CI artifact publication",
            vec![StagedBytes::artifact_creation(&key)],
            AN_HOUR_AND_A_HALF,
            Disposition::ArtifactCreation,
        )
        .await;
        storage.put(&key, b"unowned artifact").await.unwrap();

        let report =
            recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, Some(&db)).await;

        assert_eq!(
            report,
            RecoveryReport {
                discarded_publications: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(
            !storage.exists(&key).await.unwrap(),
            "a final blob with no owning artifact row must not survive forever"
        );
    }

    /// The row lookup, not the optional marker, is the destructive-action
    /// guard. Mutating or bypassing `exists_by_file_path` deletes these live
    /// artifacts and fails on their bytes, not merely on a report counter.
    #[tokio::test]
    async fn live_artifact_rows_protect_blobs_with_or_without_a_commit_marker() {
        let root = tempfile::tempdir().unwrap();
        let storage = OpaqueStorage::new(root.path());
        let (db, _) = repository_db().await;
        let mut keys = Vec::new();

        for (suffix, committed) in [("cccccccc", false), ("dddddddd", true)] {
            let key = BlobKey::new(format!(
                "artifacts/jobs/42/{suffix}-1111-4111-8111-111111111111-report.tar"
            ))
            .unwrap();
            let publication_id = format!("{suffix}{suffix}{suffix}{suffix}");
            open_aged_with(
                &storage,
                &publication_id,
                "CI artifact publication",
                vec![StagedBytes::artifact_creation(&key)],
                AN_HOUR_AND_A_HALF,
                Disposition::ArtifactCreation,
            )
            .await;
            storage.put(&key, b"live artifact").await.unwrap();
            rg_db::ops::artifact_ops::create_artifact(
                &db,
                42,
                "report.tar",
                key.as_str(),
                13,
                None,
                None,
            )
            .await
            .unwrap();
            if committed {
                mark_committed(&storage, &publication_id).await.unwrap();
            }
            keys.push(key);
        }

        let report =
            recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, Some(&db)).await;

        assert_eq!(
            report,
            RecoveryReport {
                kept: 2,
                ..RecoveryReport::default()
            }
        );
        for key in keys {
            assert!(
                storage.exists(&key).await.unwrap(),
                "a live artifact row must protect {key} regardless of marker state"
            );
        }
    }

    /// An archive waits in `_artifacts/jobs/<job>/` until its job publishes it. A
    /// server killed in between leaves a full copy of the artifact there, and so does
    /// a pipeline that is canceled then. The rows of old versions name files in the
    /// same directories.
    #[tokio::test]
    async fn archives_of_artifacts_that_were_never_published_go_at_the_start() {
        assert_unpublished_archives_go(false).await;
    }

    #[tokio::test]
    async fn archives_of_artifacts_that_were_never_published_go_while_the_server_runs() {
        assert_unpublished_archives_go(true).await;
    }

    async fn assert_unpublished_archives_go(is_running: bool) {
        let root = tempfile::tempdir().unwrap();
        let (db, _) = repository_db().await;
        let jobs = root.path().join("_artifacts/jobs");
        let a_while_ago = std::time::SystemTime::now()
            - crate::staging::STALE_SPOOL_AGE
            - Duration::from_secs(60);
        let archive = |job: &str, name: &str, is_old: bool| {
            let path = jobs.join(job).join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"an archive").unwrap();
            if is_old {
                let times = std::fs::FileTimes::new().set_modified(a_while_ago);
                let file = std::fs::File::options().write(true).open(&path).unwrap();
                file.set_times(times).unwrap();
            }
            path
        };
        const ID: &str = "11111111-1111-4111-8111-11111111111";
        let left = [
            archive("41", &format!("{ID}1.tar"), true),
            archive("41", &format!("{ID}2.build.x86_64.tar"), true),
            archive("42", &format!("{ID}3.tar"), true),
            archive("43", &format!("{ID}9.tar"), true),
        ];
        let named = archive("42", &format!("{ID}4.tar"), true);
        let kept = [
            archive("41", &format!("{ID}5.tar"), false),
            archive("41", &format!("{ID}6.build.tar"), false),
            archive("41", "bounded.txt", true),
            archive("41", "report.tar", true),
            archive("41", &format!("{ID}7.tar.deleted-abc"), true),
            archive("not-a-job", &format!("{ID}8.tar"), true),
            named,
        ];
        // The root may have been spelled otherwise when the row was written.
        let path = format!("/data/old/_artifacts/jobs/42/{ID}4.tar");
        rg_db::ops::artifact_ops::create_artifact(&db, 42, "report", &path, 10, None, None)
            .await
            .unwrap();

        // Alone or not: a runner that staged its archive before this start may
        // publish it now.
        let report = if is_running {
            RecoveryWatch::default().pass(&db, root.path()).await
        } else {
            recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await
        };

        assert_eq!(report, RecoveryReport::default());
        for path in &left {
            assert!(!path.exists(), "{path:?} is still there");
        }
        for path in &kept {
            assert!(path.exists(), "{path:?} is gone");
        }
        assert!(!jobs.join("43").exists(), "an empty directory was left");
    }

    async fn package_version_for_recovery(
        db: &rg_db::DatabaseConnection,
        owner_id: i64,
    ) -> rg_db::entities::package_version::Model {
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            db,
            rg_db::entities::repository::ActiveModel {
                owner_id: Set(owner_id),
                name: Set("package-recovery".to_string()),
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
        let registry = rg_db::ops::package_registry_ops::create(db, repo.id, "generic")
            .await
            .unwrap();
        let package = rg_db::ops::package_ops::create(
            db,
            registry.id,
            owner_id,
            "recovery-package",
            None,
            None,
            None,
        )
        .await
        .unwrap();
        rg_db::ops::package_version_ops::create(
            db,
            package.id,
            "1.0.0",
            None,
            None,
            None,
            0,
            None,
            Some(owner_id),
        )
        .await
        .unwrap()
    }

    /// The package variant of the same crash window: a request-private object
    /// is visible, but no `package_file.storage_path` owns it yet.
    #[tokio::test]
    async fn an_interrupted_package_publication_without_a_row_discards_its_blob() {
        let root = tempfile::tempdir().unwrap();
        let storage = OpaqueStorage::new(root.path());
        let (db, _) = repository_db().await;
        let key = BlobKey::new(
            "packages/alice/demo/generic/pkg/1.0.0/objects/11111111111111111111111111111111/a.bin",
        )
        .unwrap();
        open_aged_with(
            &storage,
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "package file publication",
            vec![StagedBytes::package_file_creation(&key)],
            AN_HOUR_AND_A_HALF,
            Disposition::PackageFileCreation,
        )
        .await;
        storage.put(&key, b"unowned package file").await.unwrap();

        let report =
            recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, Some(&db)).await;

        assert_eq!(
            report,
            RecoveryReport {
                discarded_publications: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(
            !storage.exists(&key).await.unwrap(),
            "a final blob with no owning package-file row must not survive forever"
        );
    }

    /// The exact storage-path lookup, not the optional marker, is the
    /// destructive-action guard. Removing or inverting it deletes both blobs.
    #[tokio::test]
    async fn live_package_file_rows_protect_blobs_with_or_without_a_commit_marker() {
        let root = tempfile::tempdir().unwrap();
        let storage = OpaqueStorage::new(root.path());
        let (db, owner_id) = repository_db().await;
        let version = package_version_for_recovery(&db, owner_id).await;
        let mut keys = Vec::new();

        for (suffix, committed) in [("ffffffff", false), ("abababab", true)] {
            let filename = format!("{suffix}.bin");
            let key = BlobKey::new(format!(
                "packages/alice/demo/generic/pkg/1.0.0/objects/{suffix}{suffix}{suffix}{suffix}/{filename}"
            ))
            .unwrap();
            let publication_id = suffix.repeat(4);
            open_aged_with(
                &storage,
                &publication_id,
                "package file publication",
                vec![StagedBytes::package_file_creation(&key)],
                AN_HOUR_AND_A_HALF,
                Disposition::PackageFileCreation,
            )
            .await;
            storage.put(&key, b"live package file").await.unwrap();
            rg_db::ops::package_file_ops::create(
                &db,
                version.id,
                &filename,
                17,
                rg_db::ops::package_file_ops::FileDigests::default(),
                key.as_str(),
            )
            .await
            .unwrap();
            if committed {
                mark_committed(&storage, &publication_id).await.unwrap();
            }
            keys.push(key);
        }

        let report =
            recover_interrupted_deletions(&storage, INTERRUPTED_DELETION_AGE, Some(&db)).await;

        assert_eq!(
            report,
            RecoveryReport {
                kept: 2,
                ..RecoveryReport::default()
            }
        );
        for key in keys {
            assert!(
                storage.exists(&key).await.unwrap(),
                "a live package-file row must protect {key} regardless of marker state"
            );
        }
    }

    /// A failed ownership read authorizes nothing: both the final bytes and the
    /// durable intent remain for a later startup with a healthy database.
    #[tokio::test]
    async fn a_package_ownership_read_error_keeps_the_blob_and_intent() {
        let root = tempfile::tempdir().unwrap();
        let storage = OpaqueStorage::new(root.path());
        let db_without_schema = rg_db::connect_with_pool(
            "sqlite::memory:",
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        let key = BlobKey::new(
            "packages/alice/demo/generic/pkg/1.0.0/objects/cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd/a.bin",
        )
        .unwrap();
        open_aged_with(
            &storage,
            "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
            "package file publication",
            vec![StagedBytes::package_file_creation(&key)],
            AN_HOUR_AND_A_HALF,
            Disposition::PackageFileCreation,
        )
        .await;
        storage.put(&key, b"uncertain package file").await.unwrap();

        let report = recover_interrupted_deletions(
            &storage,
            INTERRUPTED_DELETION_AGE,
            Some(&db_without_schema),
        )
        .await;

        assert_eq!(report.failed, 1);
        assert!(storage.exists(&key).await.unwrap());
        assert_eq!(
            storage
                .list(Some(&BlobKey::from_segments([DELETED, JOURNAL]).unwrap()))
                .await
                .unwrap()
                .len(),
            1,
            "a DB error must leave the only durable name of the blob intact"
        );
    }

    /// Versions before this one left the directory of a deletion behind once its
    /// bytes were gone, and no journal entry names it any more.
    #[tokio::test]
    async fn the_empty_directory_of_an_old_deletion_goes_with_the_next_start() {
        let root = tempfile::tempdir().unwrap();
        let (db, _) = repository_db().await;
        let backdate = |path: &Path| {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - AN_HOUR_AND_A_HALF)
                .unwrap();
        };
        for staging in [
            "_deleted/repositories",
            "_oci_uploads/_deleted/repositories",
        ] {
            let staging = root.path().join(staging);
            let empty = staging.join("7/11111111111111111111111111111111");
            let nested = staging.join("8/22222222222222222222222222222222");
            let holding = staging.join("8/33333333333333333333333333333333");
            let young = staging.join("9/44444444444444444444444444444444");
            for directory in [&empty, &nested.join("artifacts/jobs"), &young] {
                std::fs::create_dir_all(directory).unwrap();
            }
            write_file(&holding.join("packages/demo.tgz"), "bytes");
            std::fs::create_dir_all(holding.join("lfs")).unwrap();
            for directory in [
                &empty,
                &nested.join("artifacts/jobs"),
                &nested.join("artifacts"),
                &nested,
                &holding.join("packages"),
                &holding.join("lfs"),
                &holding,
            ] {
                backdate(directory);
            }

            let report =
                recover_interrupted_storage_at(&db, root.path(), INTERRUPTED_DELETION_AGE).await;

            assert_eq!(report, RecoveryReport::default());
            assert!(!empty.exists(), "an old empty directory stayed");
            assert!(!staging.join("7").exists(), "so did the one it was in");
            assert!(!nested.exists(), "an old tree without a file stayed");
            assert!(holding.join("packages/demo.tgz").exists());
            assert!(
                holding.join("lfs").exists(),
                "a deletion with bytes is whole"
            );
            assert!(young.exists(), "another server can be about to fill it");

            recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;

            assert!(!young.exists(), "nobody else is here to fill it");
            assert!(holding.join("packages/demo.tgz").exists());
        }
    }

    /// The cache variant of the post-write/pre-upsert crash: the final archive
    /// is not a spool any more, and row-driven retention cannot discover it.
    #[tokio::test]
    async fn an_interrupted_cache_publication_without_a_row_discards_its_archive() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, _) = repository_db().await;
        let archive = root
            .path()
            .join("_ci_cache/7/aaaaaaaa.11111111111111111111111111111111.tar");
        open_aged_with(
            &storage,
            "11111111111111111111111111111111",
            "CI cache publication",
            vec![StagedBytes::cache_creation(&archive, 7).unwrap()],
            AN_HOUR_AND_A_HALF,
            Disposition::CacheCreation,
        )
        .await;
        write_file(&archive, "unowned cache archive");

        let report = recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;

        assert_eq!(
            report,
            RecoveryReport {
                discarded_publications: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(
            !archive.exists(),
            "a final cache archive with no owning row must not survive forever"
        );
    }

    /// The exact `(repo_id, file_path)` lookup is the destructive-action guard,
    /// not the optional marker. Removing or inverting it deletes both archives.
    #[tokio::test]
    async fn live_cache_rows_protect_archives_with_or_without_a_commit_marker() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, owner_id) = repository_db().await;
        let now = Utc::now();
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                owner_id: Set(owner_id),
                name: Set("cache-recovery".to_string()),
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
        let mut archives = Vec::new();

        for (suffix, committed) in [("22222222", false), ("33333333", true)] {
            let key_hash = suffix.repeat(8);
            let publication_id = suffix.repeat(4);
            let archive = root
                .path()
                .join("_ci_cache")
                .join(repo.id.to_string())
                .join(format!("{key_hash}.{publication_id}.tar"));
            open_aged_with(
                &storage,
                &publication_id,
                "CI cache publication",
                vec![StagedBytes::cache_creation(&archive, repo.id).unwrap()],
                AN_HOUR_AND_A_HALF,
                Disposition::CacheCreation,
            )
            .await;
            write_file(&archive, "live cache archive");
            rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
                &db,
                repo.id,
                &key_hash,
                None,
                archive.to_string_lossy().as_ref(),
                18,
                None,
                7,
                None,
                None,
            )
            .await
            .unwrap();
            if committed {
                mark_committed(&storage, &publication_id).await.unwrap();
            }
            archives.push(archive);
        }

        let report = recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;

        assert_eq!(
            report,
            RecoveryReport {
                kept: 2,
                ..RecoveryReport::default()
            }
        );
        for archive in archives {
            assert!(
                archive.is_file(),
                "a live cache row must protect {} regardless of marker state",
                archive.display()
            );
        }
    }

    #[tokio::test]
    async fn an_interrupted_repository_create_without_a_row_releases_its_name() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, owner_id) = repository_db().await;
        let path = root.path().join("creation-recovery/demo.git");
        open_repository_creation(
            &storage,
            "66666666666666666666666666666666",
            "repository creation",
            &path,
            owner_id,
            None,
            "demo",
        )
        .await
        .unwrap();
        write_file(&path.join("HEAD"), "ref: refs/heads/main");

        let report = recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;

        assert_eq!(
            report,
            RecoveryReport {
                discarded_creations: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(
            !path.exists(),
            "a final path with no repository row still occupies the name"
        );
        crate::repo::service::create_repo(&db, owner_id, "demo", None, false, root.path(), None)
            .await
            .expect("the recovered repository name must be creatable again");
        assert!(path.join("HEAD").is_file());
    }

    #[tokio::test]
    async fn a_live_repository_survives_even_without_a_creation_commit_marker() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, owner_id) = repository_db().await;
        crate::repo::service::create_repo(&db, owner_id, "live", None, false, root.path(), None)
            .await
            .unwrap();
        let path = root.path().join("creation-recovery/live.git");
        open_repository_creation(
            &storage,
            "77777777777777777777777777777777",
            "repository creation",
            &path,
            owner_id,
            None,
            "live",
        )
        .await
        .unwrap();

        let report = recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;

        assert_eq!(
            report,
            RecoveryReport {
                kept: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(
            path.join("HEAD").is_file(),
            "a missing marker must not let recovery delete a repository whose row exists"
        );
    }

    /// An entry of a creation whose row never committed, by an account that is
    /// gone. Its id answers "no such repository" forever, whoever holds the
    /// name the path is spelled from today.
    async fn stale_creation_entry(storage: &dyn BlobStorage, id: &str, path: &Path, name: &str) {
        open_repository_creation(
            storage,
            id,
            "repository creation",
            path,
            i64::from(i32::MAX),
            None,
            name,
        )
        .await
        .unwrap();
    }

    /// F67: the entry names its victim by path and used to decide by account
    /// id, so a name that had changed hands had its new holder's repository
    /// destroyed at the next restart.
    #[tokio::test]
    async fn a_stale_creation_entry_spares_the_account_that_holds_the_name_now() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, owner_id) = repository_db().await;
        let path = root.path().join("creation-recovery/dotfiles.git");
        stale_creation_entry(
            &storage,
            "a1111111111111111111111111111111",
            &path,
            "dotfiles",
        )
        .await;
        crate::repo::service::create_repo(
            &db,
            owner_id,
            "dotfiles",
            None,
            false,
            root.path(),
            None,
        )
        .await
        .unwrap();

        let report = recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;

        assert!(
            path.join("HEAD").is_file(),
            "a stale creation entry destroyed the repository of the name's new holder"
        );
        assert_eq!(
            report,
            RecoveryReport {
                kept: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(
            journalled_deletion_ids(&storage).await.unwrap().is_empty(),
            "the entry has nothing left to claim and must not be asked again"
        );
    }

    /// The same path, held by an organization this time: its repositories sit
    /// in another namespace of the same directory tree.
    #[tokio::test]
    async fn a_stale_creation_entry_spares_the_organization_that_holds_the_name_now() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, owner_id) = repository_db().await;
        let org =
            rg_db::ops::org_ops::create_org(&db, "reused-name", None, None, owner_id, "public")
                .await
                .unwrap();
        let path = root.path().join("reused-name/dotfiles.git");
        stale_creation_entry(
            &storage,
            "b1111111111111111111111111111111",
            &path,
            "dotfiles",
        )
        .await;
        crate::repo::service::create_repo(
            &db,
            owner_id,
            "dotfiles",
            None,
            false,
            root.path(),
            Some(org.id),
        )
        .await
        .unwrap();
        assert!(path.join("HEAD").is_file(), "fixture: wrong storage path");

        let report = recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;

        assert!(
            path.join("HEAD").is_file(),
            "a stale creation entry destroyed the organization's repository"
        );
        assert_eq!(report.kept, 1);
        assert_eq!(report.discarded_creations, 0);
    }

    /// Whether `Creation-Recovery/Dotfiles.git` and
    /// `creation-recovery/dotfiles.git` are one directory is the filesystem's
    /// answer, not the database's. A live row that differs from the path only
    /// by case is doubt, and doubt keeps the bytes and the entry.
    #[tokio::test]
    async fn a_live_row_in_another_case_keeps_the_directory_and_the_entry() {
        let root = tempfile::tempdir().unwrap();
        let storage = storage(root.path());
        let (db, owner_id) = repository_db().await;
        crate::repo::service::create_repo(
            &db,
            owner_id,
            "dotfiles",
            None,
            false,
            root.path(),
            None,
        )
        .await
        .unwrap();
        let path = root.path().join("Creation-Recovery/Dotfiles.git");
        write_file(&path.join("HEAD"), "ref: refs/heads/main");
        let entry_id = "c1111111111111111111111111111111";
        stale_creation_entry(&storage, entry_id, &path, "Dotfiles").await;

        let report = recover_interrupted_storage_at(&db, root.path(), Duration::ZERO).await;

        assert!(
            path.join("HEAD").is_file(),
            "a directory a live row may own was removed"
        );
        assert_eq!(
            report,
            RecoveryReport {
                failed: 1,
                ..RecoveryReport::default()
            }
        );
        assert!(journalled_deletion_ids(&storage)
            .await
            .unwrap()
            .contains(entry_id));
    }

    /// An entry a build without dispositions wrote carries no field at all, and
    /// it meant a deletion. Reading it as anything else would turn the first
    /// upgrade into a restore of bytes no row names.
    #[test]
    fn an_entry_written_before_dispositions_reads_as_a_deletion() {
        let entry: DeletionJournalEntry = serde_json::from_str(
            r#"{"deletion_id":"aa","what":"CI artifact","staged_at":"2026-01-01T00:00:00Z","staged":[]}"#,
        )
        .expect("an entry from a build without the field must still parse");
        assert_eq!(entry.disposition, Disposition::Destroy);
    }

    #[test]
    fn a_deletion_id_that_is_not_one_cannot_name_a_journal_key() {
        assert!(journal_key("../../etc").is_err());
        assert!(journal_key("").is_err());
        assert!(committed_key("id with spaces").is_err());
        assert!(journal_key("0123456789abcdef0123456789abcdef").is_ok());
    }
}
