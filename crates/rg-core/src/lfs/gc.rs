//! What a repository's LFS store holds, and removing what nothing needs
//! (card_9e4dd3f8330c).
//!
//! An LFS object used to live until its repository was deleted. A force-push,
//! a rewritten history or an abandoned branch left bytes in the store that
//! nobody could see or remove. An administrator can now see the store's size
//! and every object in it, ask which objects no ref's history points at, and
//! remove those.
//!
//! ## What is never removed
//!
//! * An object the history of any ref points at — branches, tags, and the
//!   server's own refs (pull request heads among them), since each of those can
//!   be checked out. A file that merely looks like a pointer counts as one
//!   here: up to 1 MiB, judged by its first 1024 bytes
//!   ([`crate::lfs::pointer::oids_needed_by_refs`]). A mistake in that
//!   direction costs disk space, in the other it costs the object.
//! * An object announced or stored within [`ORPHAN_GRACE`]. `git lfs push`
//!   uploads the objects first and moves the ref afterwards, so a fresh object
//!   nothing points at yet is a push in flight, not garbage. The bytes count,
//!   not only the row: a row left by an upload that never finished may be days
//!   old when the next attempt completes it (`last_claimed_at`).
//! * An object whose publication is in progress (its row holds the lease).
//! * An object a push was told, within [`ORPHAN_GRACE`], is already stored
//!   (`last_claimed_at`). That push sends no bytes and moves its ref
//!   afterwards, so until then the object looks exactly like an old orphan.
//!
//! Nothing is removed on the strength of an old answer: [`prune`] reads the
//! refs again itself, after the administrator chose, and each object goes only
//! under its row's publication lease, taken by a conditional `UPDATE` that
//! repeats the age and lease checks. The lease is held while the bytes are
//! deleted and the row goes last, so an upload of the same object in that
//! window waits and publishes fresh bytes rather than reusing ones about to
//! disappear (card_10864c45e31e).
//!
//! The refs are read once more with the leases taken. If one has moved since the
//! history was read, the leases are given back and the history is read again; a
//! repository whose refs do not hold still keeps the object. What is published
//! after that has asked first: a commit made through the API or by applying a
//! suggestion marks the objects it names (`crate::lfs::hold`) and is refused
//! while one of them is leased (card_a4d189b0974c). A push that points a branch
//! back at old history without the LFS client's batch request marks nothing, and
//! in that last moment can still name an object that goes.
//!
//! Nor does a lease outlast a removal that stalls. It is renewed before each
//! object, not while that object's bytes are being deleted. A removal held up
//! there for longer than an upload waits before it takes a lease over can wake
//! up and delete the bytes that upload has just stored or reused. The row then
//! stays, because the lease is no longer the removal's, but it names bytes that
//! are gone until somebody uploads them again. Closing either window takes a
//! lock on the objects that the server's writers share with the clean-up.
//!
//! ## Shared objects
//!
//! A fork and a merged pull request get their own row and their own storage
//! key for every object they share with another repository — on local storage
//! the bytes are a hard link. Removing one repository's object therefore
//! removes its row and its key and never another repository's copy.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use sea_orm::DatabaseConnection;
use serde::Serialize;

use crate::blob_storage::BlobStorage;
use crate::lease::LeaseHold;
use crate::lfs::service::LfsRepository;
use rg_db::entities::lfs_object::Model as LfsObject;

/// How old an object nothing points at must be before it may be removed.
///
/// A push uploads its objects and then updates the ref; a day is far longer
/// than any push takes, and short enough that a mistaken upload does not
/// stay forever.
pub const ORPHAN_GRACE: Duration = Duration::hours(24);

/// The store's size, as the settings page shows it.
#[derive(Debug, Serialize, PartialEq)]
pub struct LfsUsage {
    pub object_count: u64,
    pub total_bytes: i64,
}

/// One object as the settings page lists it.
#[derive(Debug, Serialize, PartialEq)]
pub struct LfsObjectView {
    pub oid: String,
    pub size: i64,
    /// `false` for an object announced to the batch API whose bytes never
    /// arrived.
    pub uploaded: bool,
    pub created_at: DateTime<Utc>,
}

impl From<&LfsObject> for LfsObjectView {
    fn from(row: &LfsObject) -> Self {
        Self {
            oid: row.oid.clone(),
            size: row.size,
            uploaded: row.uploaded,
            created_at: row.created_at,
        }
    }
}

/// How many objects the store holds and how many bytes they declare.
pub async fn usage(db: &DatabaseConnection, repo_id: i64) -> Result<LfsUsage> {
    let (object_count, total_bytes) = rg_db::ops::lfs_object_ops::usage(db, repo_id).await?;
    Ok(LfsUsage {
        object_count,
        total_bytes,
    })
}

/// One page of the store, oldest first, and the cursor of the next page.
pub async fn list_objects(
    db: &DatabaseConnection,
    repo_id: i64,
    cursor: Option<&str>,
    limit: Option<u64>,
) -> Result<(Vec<LfsObjectView>, Option<String>)> {
    let limit = crate::lfs::locks::page_size(limit)?;
    let after_id = match cursor.filter(|cursor| !cursor.is_empty()) {
        Some(raw) => Some(crate::lfs::locks::parse_lock_id(raw, "cursor")?),
        None => None,
    };
    let (rows, more) = rg_db::ops::lfs_object_ops::list_page(db, repo_id, after_id, limit).await?;
    let next = more
        .then(|| rows.last().map(|row| row.id.to_string()))
        .flatten();
    Ok((rows.iter().map(LfsObjectView::from).collect(), next))
}

/// The objects nothing needs and that are old enough to go, as of `now`.
pub async fn find_orphans(
    db: &DatabaseConnection,
    repo_id: i64,
    repo_path: &Path,
    now: DateTime<Utc>,
) -> Result<Vec<LfsObjectView>> {
    let cutoff = now - ORPHAN_GRACE;
    let rows = rg_db::ops::lfs_object_ops::list_by_repo(db, repo_id).await?;
    let unknown = BTreeSet::new();
    let candidates = rows
        .iter()
        .filter(|row| is_orphan(row, &unknown, cutoff))
        .map(|row| row.oid.clone())
        .collect();
    let referenced = referenced_oids(repo_path, candidates).await?;
    Ok(rows
        .iter()
        .filter(|row| is_orphan(row, &referenced, cutoff))
        .map(LfsObjectView::from)
        .collect())
}

fn is_orphan(row: &LfsObject, referenced: &BTreeSet<String>, cutoff: DateTime<Utc>) -> bool {
    row.created_at < cutoff
        && !claimed_since(row, cutoff)
        && row.publisher_token.is_none()
        && !referenced.contains(&row.oid)
}

fn claimed_since(row: &LfsObject, cutoff: DateTime<Utc>) -> bool {
    row.last_claimed_at.is_some_and(|claimed| claimed >= cutoff)
}

/// Which of `candidates` the repository's refs may still need.
pub(crate) async fn referenced_oids(
    repo_path: &Path,
    candidates: BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let path = repo_path.to_path_buf();
    crate::blocking::run_blocking_git("LFS reference scan", move || {
        crate::lfs::pointer::oids_needed_by_refs(&path, &candidates)
    })
    .await
    .context("failed to read which LFS objects the repository's refs point at")
}

/// What [`prune`] did with each object it was asked to remove.
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct PruneOutcome {
    /// Removed: row and stored bytes.
    pub deleted: Vec<String>,
    /// Kept, each with the reason.
    pub kept: Vec<KeptObject>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct KeptObject {
    pub oid: String,
    pub reason: &'static str,
}

/// Objects leased at a time by [`prune`], and so how many uploads and pushes of
/// them can meet a lease at once.
const REMOVAL_BATCH: usize = 100;

/// How often [`prune`] reads the history again because the refs moved.
const PRUNE_ATTEMPTS: usize = 3;

/// Remove the objects named in `oids` that are, as of `now`, orphans — and
/// keep, with a reason, every one that is not.
pub async fn prune(
    db: &DatabaseConnection,
    storage: &dyn BlobStorage,
    repo_root: &Path,
    repo: LfsRepository<'_>,
    repo_path: &Path,
    oids: &[String],
    now: DateTime<Utc>,
) -> Result<PruneOutcome> {
    Removal {
        db,
        storage,
        legacy_root: crate::lfs::service::lfs_root(repo_root, repo.owner, repo.name),
        repo,
        repo_path,
        cutoff: now - ORPHAN_GRACE,
        outcome: PruneOutcome::default(),
    }
    .run(oids.iter().cloned().collect(), || async {})
    .await
}

/// One [`prune`].
struct Removal<'a> {
    db: &'a DatabaseConnection,
    storage: &'a dyn BlobStorage,
    legacy_root: PathBuf,
    repo: LfsRepository<'a>,
    repo_path: &'a Path,
    cutoff: DateTime<Utc>,
    outcome: PruneOutcome,
}

impl Removal<'_> {
    /// `history_read` runs each time between reading the history and taking
    /// the first lease; tests move a ref there.
    async fn run<F, Fut>(
        mut self,
        wanted: BTreeSet<String>,
        history_read: F,
    ) -> Result<PruneOutcome>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = ()>,
    {
        let mut pending = wanted;
        for _ in 0..PRUNE_ATTEMPTS {
            if pending.is_empty() {
                break;
            }
            // The refs before the history behind them, so that a ref that moves
            // while it is being read shows up as a change.
            let refs = self.refs().await?;
            let unused = self.unused(&pending).await?;
            history_read().await;
            pending = self.remove(unused, &refs).await?;
        }
        for oid in &pending {
            self.keep(
                oid,
                "the repository's refs kept changing while its history was read; try again",
            );
        }
        self.outcome.deleted.sort();
        self.outcome
            .kept
            .sort_by(|one, other| one.oid.cmp(&other.oid));
        Ok(self.outcome)
    }

    fn keep(&mut self, oid: &str, reason: &'static str) {
        self.outcome.kept.push(KeptObject {
            oid: oid.to_string(),
            reason,
        });
    }

    /// Every ref with the object it names.
    async fn refs(&self) -> Result<Vec<(String, String)>> {
        let path = self.repo_path.to_path_buf();
        let mut refs = crate::blocking::run_blocking_git("LFS clean-up ref reading", move || {
            Ok(rg_git::ref_advertisement::collect(&path)?.refs)
        })
        .await
        .context("failed to read the refs an LFS clean-up depends on")?;
        refs.sort();
        Ok(refs)
    }

    /// The rows of those of `wanted` that nothing needs. The others are kept.
    ///
    /// Read now, after the administrator chose: the list they chose from is
    /// minutes old, and a push may have pointed a ref at one of them since.
    async fn unused(&mut self, wanted: &BTreeSet<String>) -> Result<Vec<LfsObject>> {
        let referenced = referenced_oids(self.repo_path, wanted.clone()).await?;
        let mut rows: HashMap<String, LfsObject> =
            rg_db::ops::lfs_object_ops::list_by_repo(self.db, self.repo.id)
                .await?
                .into_iter()
                .map(|row| (row.oid.clone(), row))
                .collect();
        let mut unused = Vec::new();
        for oid in wanted {
            let Some(row) = rows.remove(oid) else {
                self.keep(oid, "this repository has no such object");
                continue;
            };
            if referenced.contains(oid) {
                self.keep(oid, "a ref's history points at it");
            } else if row.created_at >= self.cutoff {
                self.keep(
                    oid,
                    "uploaded too recently; a push may still point a ref at it",
                );
            } else if claimed_since(&row, self.cutoff) {
                self.keep(
                    oid,
                    "a push was recently told it is stored and may still point a ref at it",
                );
            } else {
                unused.push(row);
            }
        }
        Ok(unused)
    }

    /// Remove `unused`, as long as the refs are the ones its history was read
    /// from. Returns the objects that were not judged because they are not.
    ///
    /// The refs are compared after the leases are taken. Whoever marks an
    /// object before pointing a ref at it ([`crate::lfs::hold`], a push's batch
    /// request) then either came before the lease, which was refused, or finds
    /// the lease and does not point the ref. Whoever marks nothing has moved
    /// the ref by now and is seen here.
    async fn remove(
        &mut self,
        unused: Vec<LfsObject>,
        refs: &[(String, String)],
    ) -> Result<BTreeSet<String>> {
        for (index, batch) in unused.chunks(REMOVAL_BATCH).enumerate() {
            let token = crate::lease::new_token();
            let mut leased = Vec::with_capacity(batch.len());
            for row in batch {
                let hold = lease_hold(self.db, row.id, &token);
                match rg_db::ops::lfs_object_ops::lease_unused_for_removal(
                    self.db,
                    self.repo.id,
                    row.id,
                    &token,
                    self.cutoff,
                )
                .await
                {
                    Ok(true) => leased.push((row, hold)),
                    Ok(false) => {
                        hold.forget();
                        self.keep(&row.oid, "an upload or a push of it is in progress");
                    }
                    Err(error) => {
                        self.release(&leased, &token).await;
                        return Err(error);
                    }
                }
            }
            if leased.is_empty() {
                continue;
            }
            let unchanged = self.refs().await.map(|now| now == refs);
            if !matches!(unchanged, Ok(true)) {
                self.release(&leased, &token).await;
                unchanged?;
                return Ok(leased
                    .into_iter()
                    .map(|(row, _)| row)
                    .chain(unused.iter().skip((index + 1) * REMOVAL_BATCH))
                    .map(|row| row.oid.clone())
                    .collect());
            }
            for (position, (row, hold)) in leased.iter().enumerate() {
                if let Err(error) = self.remove_leased(row, hold, &token).await {
                    self.release(&leased[position + 1..], &token).await;
                    return Err(error);
                }
            }
        }
        Ok(BTreeSet::new())
    }

    /// Delete one object under its row's publication lease, held from before
    /// the bytes go until the row does: a new upload of the same object waits
    /// for it instead of finding the old bytes still in place, reusing them and
    /// losing them a moment later (card_10864c45e31e), and no push is told the
    /// object is stored.
    ///
    /// Cut short from here on, it leaves a row that no longer promises the
    /// bytes: nobody can tell how many of them had gone.
    async fn remove_leased(
        &mut self,
        row: &LfsObject,
        lease: &LeaseHold,
        token: &str,
    ) -> Result<()> {
        use rg_db::ops::lfs_object_ops;

        let removing = lfs_object_ops::removing_token(token);
        let removal = removal_hold(self.db, row.id, &removing);
        // The others of the batch went first, however long that took. The
        // lease runs out for all of them at once unless it is renewed here.
        let begun = lfs_object_ops::begin_removal(self.db, row.id, token).await?;
        lease.forget();
        if !begun {
            removal.forget();
            self.keep(&row.oid, "an upload or a push of it is in progress");
            return Ok(());
        }
        removal
            .scope(remove_stored_bytes(
                self.storage,
                &self.legacy_root,
                self.repo,
                &row.oid,
            ))
            .await;
        let deleted =
            lfs_object_ops::delete_leased(self.db, self.repo.id, row.id, &removing).await?;
        removal.forget();
        if !deleted {
            // Only a takeover of a lease held past its expiry gets here. The
            // bytes are gone and the row still promises them, so say so.
            tracing::error!(
                repo_id = self.repo.id,
                oid = %row.oid,
                "the lease of an LFS object being removed was taken over before its row went: \
                 the stored bytes are already deleted"
            );
            self.keep(&row.oid, "its removal was interrupted; upload it again");
            return Ok(());
        }
        self.outcome.deleted.push(row.oid.clone());
        Ok(())
    }

    /// Give back this removal's own leases. One that cannot be given back runs
    /// out by itself, and the object's next upload takes it over.
    async fn release(&self, leased: &[(&LfsObject, LeaseHold)], token: &str) {
        for (row, hold) in leased {
            match rg_db::ops::lfs_object_ops::release_publication_lease(self.db, row.id, token)
                .await
            {
                Ok(_) => hold.forget(),
                Err(error) => tracing::warn!(
                    repo_id = self.repo.id,
                    oid = %row.oid,
                    error = %format!("{error:#}"),
                    "failed to release the lease of an LFS object that is not removed after all"
                ),
            }
        }
    }
}

/// Gives back the lease of an object nothing has been deleted of yet.
fn lease_hold(db: &DatabaseConnection, id: i64, token: &str) -> LeaseHold {
    let (db, token) = (db.clone(), token.to_string());
    LeaseHold::new("the lease of an unused LFS object", async move {
        rg_db::ops::lfs_object_ops::release_publication_lease(&db, id, &token).await
    })
}

/// Leaves an object whose bytes were being deleted as one that is not stored.
fn removal_hold(db: &DatabaseConnection, id: i64, removing: &str) -> LeaseHold {
    let (db, removing) = (db.clone(), removing.to_string());
    LeaseHold::new("the lease of an LFS object being removed", async move {
        rg_db::ops::lfs_object_ops::abandon_removal(&db, id, &removing).await
    })
}

/// Remove every place the object's bytes may be stored for this repository:
/// both blob keys and both legacy files. A failure is logged, not returned —
/// the row is already gone, and bytes nothing claims are a leak, not a fault a
/// caller could repair.
async fn remove_stored_bytes(
    storage: &dyn BlobStorage,
    legacy_root: &Path,
    repo: LfsRepository<'_>,
    oid: &str,
) {
    for compressed in [true, false] {
        let key = match crate::lfs::service::lfs_object_key(repo.owner, repo.name, oid, compressed)
        {
            Ok(key) => key,
            Err(error) => {
                tracing::warn!(oid, error = %format!("{error:#}"), "invalid LFS object key");
                continue;
            }
        };
        if let Err(error) = storage.delete(&key).await {
            tracing::warn!(
                repo_id = repo.id,
                oid,
                blob_key = %key,
                error = %format!("{error:#}"),
                "an unused LFS object's stored bytes could not be removed; they stay behind once \
                 its row goes"
            );
        }
    }
    let legacy = legacy_root.join(&oid[..2]).join(oid);
    for path in [legacy.with_extension("zst"), legacy] {
        crate::platform::fs::discard_file_async("unused LFS object", &path).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(oid: &str, age_hours: i64, publishing: bool, now: DateTime<Utc>) -> LfsObject {
        LfsObject {
            id: 1,
            repo_id: 1,
            oid: oid.to_string(),
            size: 1,
            uploaded: true,
            created_at: now - Duration::hours(age_hours),
            publisher_token: publishing.then(|| "token".to_string()),
            publisher_since: publishing.then_some(now),
            last_claimed_at: None,
        }
    }

    /// A bare repository with one empty commit and an old stored object no ref
    /// names, and a commit on no ref whose file points at that object.
    async fn repository_with_an_orphan(
        dir: &Path,
    ) -> (DatabaseConnection, PathBuf, LfsObject, String) {
        let git = |args: &[&str], cwd: &Path| {
            let output = rg_git::cli_gateway::global_gateway()
                .as_ref()
                .unwrap()
                .run_with_env(
                    args,
                    Some(cwd),
                    &[
                        ("GIT_AUTHOR_NAME", "gc"),
                        ("GIT_AUTHOR_EMAIL", "gc@example.invalid"),
                        ("GIT_COMMITTER_NAME", "gc"),
                        ("GIT_COMMITTER_EMAIL", "gc@example.invalid"),
                    ],
                )
                .unwrap();
            output.ensure_success().unwrap();
            output.stdout_str().trim().to_string()
        };
        let db = crate::test_support::migrated_memory_database().await;
        let oid = "a".repeat(64);
        let mut old = row(&oid, 48, false, Utc::now());
        old.id = rg_db::ops::lfs_object_ops::create(
            &db,
            rg_db::entities::lfs_object::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: sea_orm::Set(1),
                oid: sea_orm::Set(oid.clone()),
                size: sea_orm::Set(1),
                uploaded: sea_orm::Set(true),
                created_at: sea_orm::Set(old.created_at),
                publisher_token: sea_orm::Set(None),
                publisher_since: sea_orm::Set(None),
                last_claimed_at: sea_orm::Set(None),
            },
        )
        .await
        .unwrap()
        .id;
        let work = dir.join("work");
        std::fs::create_dir(&work).unwrap();
        git(&["init", "-q", "-b", "main"], &work);
        git(&["commit", "-q", "--allow-empty", "-m", "first"], &work);
        std::fs::write(
            work.join("large.bin"),
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 1\n"),
        )
        .unwrap();
        git(&["add", "large.bin"], &work);
        git(&["commit", "-q", "-m", "pointer"], &work);
        let pointer = git(&["rev-parse", "HEAD"], &work);
        let bare = dir.join("repo.git");
        git(
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            dir,
        );
        git(&["update-ref", "refs/heads/main", "HEAD~1"], &bare);
        (db, bare, old, pointer)
    }

    fn removal<'a>(
        db: &'a DatabaseConnection,
        storage: &'a dyn BlobStorage,
        bare: &'a Path,
    ) -> Removal<'a> {
        Removal {
            db,
            storage,
            legacy_root: bare.join("legacy"),
            repo: LfsRepository {
                id: 1,
                owner: "owner",
                name: "repo",
            },
            repo_path: bare,
            cutoff: Utc::now() - ORPHAN_GRACE,
            outcome: PruneOutcome::default(),
        }
    }

    fn point(bare: &Path, name: &str, commit: &str) {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(&["update-ref", name, commit], Some(bare))
            .unwrap()
            .ensure_success()
            .unwrap();
    }

    /// card_a4d189b0974c: the history says nothing needs the object, and then
    /// a ref that does appears. The leases are taken by then; the refs, read
    /// again, tell.
    #[tokio::test]
    async fn a_ref_that_appears_after_the_history_was_read_keeps_the_object() {
        let dir = tempfile::tempdir().unwrap();
        let (db, bare, object, pointer) = repository_with_an_orphan(dir.path()).await;
        let storage = crate::blob_storage::LocalBlobStorage::new(dir.path().join("blobs"));
        let wanted = BTreeSet::from([object.oid.clone()]);

        let outcome = removal(&db, &storage, &bare)
            .run(wanted.clone(), || async {
                point(&bare, "refs/heads/back", &pointer)
            })
            .await
            .unwrap();
        assert_eq!(outcome.deleted, Vec::<String>::new());
        assert_eq!(outcome.kept[0].reason, "a ref's history points at it");
        let row = rg_db::ops::lfs_object_ops::find_by_repo_and_oid(&db, 1, &object.oid)
            .await
            .unwrap()
            .expect("the object is kept");
        assert_eq!(row.publisher_token, None, "the lease was not given back");

        // The control: without that ref the same call removes it.
        point(&bare, "refs/heads/back", "refs/heads/main");
        let outcome = removal(&db, &storage, &bare)
            .run(wanted.clone(), || async {})
            .await
            .unwrap();
        assert_eq!(outcome.deleted, [object.oid]);
    }

    /// Refs that never hold still say nothing about what they need.
    #[tokio::test]
    async fn an_object_is_kept_while_the_refs_keep_changing() {
        let dir = tempfile::tempdir().unwrap();
        let (db, bare, object, _) = repository_with_an_orphan(dir.path()).await;
        let storage = crate::blob_storage::LocalBlobStorage::new(dir.path().join("blobs"));
        let readings = std::cell::Cell::new(0);

        let outcome = removal(&db, &storage, &bare)
            .run(BTreeSet::from([object.oid.clone()]), || async {
                readings.set(readings.get() + 1);
                let name = format!("refs/heads/unrelated-{}", readings.get());
                point(&bare, &name, "refs/heads/main");
            })
            .await
            .unwrap();

        assert_eq!(readings.get(), PRUNE_ATTEMPTS);
        assert_eq!(outcome.deleted, Vec::<String>::new());
        assert!(outcome.kept[0].reason.contains("kept changing"));
    }

    #[test]
    fn only_an_old_unreferenced_idle_object_is_an_orphan() {
        let now = Utc::now();
        let cutoff = now - ORPHAN_GRACE;
        let referenced = BTreeSet::from(["a".repeat(64)]);
        assert!(!is_orphan(
            &row(&"a".repeat(64), 48, false, now),
            &referenced,
            cutoff
        ));
        assert!(!is_orphan(
            &row(&"b".repeat(64), 1, false, now),
            &referenced,
            cutoff
        ));
        assert!(!is_orphan(
            &row(&"b".repeat(64), 48, true, now),
            &referenced,
            cutoff
        ));
        assert!(is_orphan(
            &row(&"b".repeat(64), 48, false, now),
            &referenced,
            cutoff
        ));
    }
}
