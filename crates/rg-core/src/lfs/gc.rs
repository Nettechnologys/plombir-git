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
//! refs again itself, after the administrator chose, and the history behind them
//! as they were at that moment.
//!
//! ## Beside everything else that goes on
//!
//! The history takes long to read, and is read while others go on working. Then
//! the objects go, a few at a time, and only while the clean-up has the lock on
//! the objects of the repository to itself ([`crate::repo::objects`]). Whoever
//! moves a ref shares it, a push without git-lfs among them, and so does whoever
//! stores an LFS object. So with the lock in hand
//!
//! * the refs stand still. If one leads to something that was not read, nothing
//!   is removed and the history is read again;
//! * nobody stores or reuses an object that is being removed, however long that
//!   takes. An upload waits, and then stores its bytes anew.
//!
//! The clean-up never waits for the lock. While somebody else has it, or it cannot
//! be had, the objects stay, and the answer says why.
//!
//! The batch API takes no lock to say that an object is stored: it claims the row
//! ([`crate::lfs::service::claim_stored_object`]). So a removal begins with the
//! row's publication lease, taken by one `UPDATE` that repeats the checks of age,
//! and ends with the row (card_10864c45e31e). Cut short in between it leaves a row
//! that promises nothing.
//!
//! ## Shared objects
//!
//! A fork and a merged pull request get their own row and their own storage
//! key for every object they share with another repository — on local storage
//! the bytes are a hard link. Removing one repository's object therefore
//! removes its row and its key and never another repository's copy.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use sea_orm::DatabaseConnection;
use serde::Serialize;

use crate::blob_storage::BlobStorage;
use crate::lease::LeaseHold;
use crate::lfs::pointer::Roots;
use crate::lfs::service::LfsRepository;
use crate::operation_lock::{self, OperationLock, Subject};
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

/// Objects [`prune`] removes before it lets others go on.
const REMOVAL_BATCH: usize = 100;

/// How long it goes on with one batch: whoever writes waits half a minute, and a
/// slow store can take longer than that over a hundred objects.
const REMOVAL_TIME: std::time::Duration = std::time::Duration::from_secs(2);

/// How long it leaves them: whoever waits for the lock asks several times.
const PAUSE: std::time::Duration = crate::operation_lock::ASKS_EVERY.saturating_mul(5);

/// How often [`prune`] reads the history again because the refs moved.
const PRUNE_ATTEMPTS: usize = 3;

/// Remove the objects named in `oids` that are, as of `now`, orphans — and
/// keep, with a reason, every one that is not.
///
/// The caller keeps the repository where it is
/// ([`crate::repo::service::keep_storage_in_place`]).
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
        repo_root,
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
    repo_root: &'a Path,
    repo: LfsRepository<'a>,
    repo_path: &'a Path,
    cutoff: DateTime<Utc>,
    outcome: PruneOutcome,
}

impl Removal<'_> {
    /// `history_read` runs each time between reading the history and asking for
    /// the lock; tests move a ref there.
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
            let (roots, unused) = self.unused(&pending).await?;
            history_read().await;
            pending = self.remove(&unused, &roots).await?;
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

    /// What the refs lead to now, and the rows of those of `wanted` that nothing
    /// there needs. The others are kept.
    ///
    /// Read now, after the administrator chose: the list they chose from is
    /// minutes old, and a push may have pointed a ref at one of them since.
    async fn unused(&mut self, wanted: &BTreeSet<String>) -> Result<(Roots, Vec<LfsObject>)> {
        let (path, candidates) = (self.repo_path.to_path_buf(), wanted.clone());
        let read = crate::blocking::run_blocking_git("LFS reference scan", move || {
            let roots = Roots::of(&path)?;
            let referenced = crate::lfs::pointer::oids_needed_by(&path, &roots, &candidates)?;
            Ok((roots, referenced))
        });
        let (roots, referenced) = read
            .await
            .context("failed to read which LFS objects the repository's refs point at")?;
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
        Ok((roots, unused))
    }

    /// Remove `unused`, as long as the refs lead to nothing but `roots`, which its
    /// history was read from. Returns the objects that have to be judged again
    /// because a ref leads elsewhere by now.
    async fn remove(&mut self, unused: &[LfsObject], roots: &Roots) -> Result<BTreeSet<String>> {
        let mut left = unused;
        while !left.is_empty() {
            if left.len() < unused.len() {
                tokio::time::sleep(PAUSE).await;
            }
            let batch = &left[..left.len().min(REMOVAL_BATCH)];
            let done = match self.alone().await {
                Ok(objects) => objects.scope(self.remove_batch(batch, roots)).await?,
                Err(reason) => {
                    for row in batch {
                        self.keep(&row.oid, reason);
                    }
                    Some(batch.len())
                }
            };
            let Some(done) = done else {
                return Ok(left.iter().map(|row| row.oid.clone()).collect());
            };
            left = &left[done..];
        }
        Ok(BTreeSet::new())
    }

    /// The lock on the objects of the repository, or why nothing can be removed.
    async fn alone(&self) -> std::result::Result<OperationLock, &'static str> {
        // A pass of a mirror stores its objects first and moves the refs when it
        // has them all, which can take longer than an object without a ref is
        // kept. None begins while this is held: the lock on the objects holds it
        // along.
        let clone = self.if_free(
            Subject::MirrorClone(self.repo.id),
            "its mirror is being synced right now; try again once that is done",
        );
        let objects = self.if_free(
            Subject::Objects(self.repo.id),
            "something is being pushed to this repository, or stored or changed in it, right \
             now; try again",
        );
        clone.await?.scope(objects).await
    }

    async fn if_free(
        &self,
        subject: Subject,
        busy: &'static str,
    ) -> std::result::Result<OperationLock, &'static str> {
        match operation_lock::take_if_free(self.repo_root, subject).await {
            Ok(lock) => lock.ok_or(busy),
            Err(error) => {
                tracing::warn!(
                    repo_id = self.repo.id,
                    error = %format!("{error:#}"),
                    "unused LFS objects were not removed: nothing tells whether somebody is at \
                     work in the repository"
                );
                Err("the server could not lock the repository's objects; its log says why")
            }
        }
    }

    /// Remove `batch` with the objects of the repository to itself, and say how much
    /// of it there was time for. Nothing if the refs lead to something else than
    /// `roots`.
    async fn remove_batch(&mut self, batch: &[LfsObject], roots: &Roots) -> Result<Option<usize>> {
        let began = std::time::Instant::now();
        let path = self.repo_path.to_path_buf();
        let now =
            crate::blocking::run_blocking_git("LFS clean-up ref reading", move || Roots::of(&path));
        let now = now
            .await
            .context("failed to read the refs an LFS clean-up depends on")?;
        if !roots.include(&now) {
            return Ok(None);
        }
        for (done, row) in batch.iter().enumerate() {
            // At least one, or it would never come to an end.
            if done > 0 && began.elapsed() >= REMOVAL_TIME {
                return Ok(Some(done));
            }
            self.remove_object(row).await?;
        }
        Ok(Some(batch.len()))
    }

    /// Delete one object under its row's publication lease, held from before the
    /// bytes go until the row does: meanwhile no push is told that the object is
    /// stored.
    ///
    /// Cut short from here on, it leaves a row that no longer promises the
    /// bytes: nobody can tell how many of them had gone.
    async fn remove_object(&mut self, row: &LfsObject) -> Result<()> {
        use rg_db::ops::lfs_object_ops;

        let removing = lfs_object_ops::removing_token(&crate::lease::new_token());
        let hold = removal_hold(self.db, row.id, &removing);
        let leased = lfs_object_ops::lease_unused_for_removal(
            self.db,
            self.repo.id,
            row.id,
            &removing,
            self.cutoff,
        );
        if !leased.await? {
            hold.forget();
            self.keep(&row.oid, "an upload or a push of it is in progress");
            return Ok(());
        }
        let stored = remove_stored_bytes(self.storage, self.repo_root, self.repo, &row.oid);
        hold.scope(stored).await;
        let deleted =
            lfs_object_ops::delete_leased(self.db, self.repo.id, row.id, &removing).await?;
        hold.forget();
        if !deleted {
            // Nobody takes the lease of a removal that has the lock.
            tracing::error!(
                repo_id = self.repo.id,
                oid = %row.oid,
                "the row of an LFS object changed while it was removed: the stored bytes are \
                 already deleted"
            );
            self.keep(&row.oid, "its removal was interrupted; upload it again");
            return Ok(());
        }
        self.outcome.deleted.push(row.oid.clone());
        Ok(())
    }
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
    repo_root: &Path,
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
    let legacy = crate::lfs::service::lfs_root(repo_root, repo.owner, repo.name)
        .join(&oid[..2])
        .join(oid);
    for path in [legacy.with_extension("zst"), legacy] {
        match operation_lock::remove_file(&path).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => tracing::warn!(
                repo_id = repo.id,
                oid,
                path = %path.display(),
                %error,
                "an unused LFS object's file could not be removed; it stays behind once its row goes"
            ),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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

    fn git(args: &[&str], cwd: &Path) -> String {
        let who = [
            ("GIT_AUTHOR_NAME", "gc"),
            ("GIT_AUTHOR_EMAIL", "gc@example.invalid"),
            ("GIT_COMMITTER_NAME", "gc"),
            ("GIT_COMMITTER_EMAIL", "gc@example.invalid"),
        ];
        let git = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let output = git.run_with_env(args, Some(cwd), &who).unwrap();
        output.ensure_success().unwrap();
        output.stdout_str().trim().to_string()
    }

    /// A bare repository with one empty commit and an old stored object no ref
    /// names, and a commit on no ref whose file points at that object.
    async fn repository_with_an_orphan(
        dir: &Path,
    ) -> (DatabaseConnection, PathBuf, LfsObject, String) {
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
            repo_root: bare.parent().unwrap(),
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
        git(&["update-ref", name, commit], bare);
    }

    /// card_a4d189b0974c: the history says nothing needs the object, and then
    /// a ref that does appears. The refs, read again under the lock, tell.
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

    /// Where the process of the test below that pushes finds its repository.
    const PUSHES_IN: &str = "PLOMBIR_TEST_LFS_PUSHES_IN";

    /// card_033274aa098f: a push of old history without git-lfs asks for nothing
    /// and marks nothing. Here another server is about to move the ref while this
    /// one cleans up.
    #[tokio::test]
    async fn a_push_through_another_server_keeps_the_object_it_names() {
        if let Some(root) = std::env::var_os(PUSHES_IN) {
            let root = PathBuf::from(root);
            let inside = root.clone();
            let push = crate::blocking::change_repository("pushing", move || {
                let pointer = std::fs::read_to_string(inside.join("pointer"))?;
                std::fs::write(inside.join("started"), "")?;
                while !inside.join("finish").exists() {
                    anyhow::ensure!(inside.exists(), "the test is over");
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                point(&inside.join("repo.git"), "refs/heads/back", &pointer);
                Ok(())
            });
            crate::repo::objects::while_kept(&root, 1, push)
                .await
                .unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (db, bare, object, pointer) = repository_with_an_orphan(root).await;
        std::fs::write(root.join("pointer"), pointer).unwrap();
        let storage = crate::blob_storage::LocalBlobStorage::new(root);
        let repo = LfsRepository {
            id: 1,
            owner: "owner",
            name: "repo",
        };
        let oids = [object.oid.clone()];
        let clean_up = || prune(&db, &storage, root, repo, &bare, &oids, Utc::now());

        let mut server = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "lfs::gc::tests::a_push_through_another_server_keeps_the_object_it_names",
            ])
            .env(PUSHES_IN, root)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !root.join("started").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the other server never got to the push");
        let meanwhile = clean_up().await.unwrap();
        std::fs::write(root.join("finish"), "").unwrap();
        assert!(server.wait().unwrap().success());

        assert_eq!(
            meanwhile.deleted,
            Vec::<String>::new(),
            "the branch was given a file whose object is gone"
        );
        assert!(
            meanwhile.kept[0].reason.contains("try again"),
            "{meanwhile:?}"
        );
        let after = clean_up().await.unwrap();
        assert_eq!(after.kept[0].reason, "a ref's history points at it");
        // The control: it goes with the branch, and the lock was given back.
        point(&bare, "refs/heads/back", "refs/heads/main");
        assert_eq!(clean_up().await.unwrap().deleted, oids);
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
                // One that is there already leads to nothing new.
                point(&bare, "refs/heads/same", "refs/heads/main");
                let tree = "refs/heads/main^{tree}";
                point(
                    &bare,
                    &name,
                    &git(&["commit-tree", tree, "-m", &name], &bare),
                );
            })
            .await
            .unwrap();

        assert_eq!(readings.get(), PRUNE_ATTEMPTS);
        assert_eq!(outcome.deleted, Vec::<String>::new());
        assert!(outcome.kept[0].reason.contains("kept changing"));
    }

    /// The other reasons to leave an object for later: a pass of the mirror, which
    /// may have stored it days ago for refs it has yet to publish, and a file
    /// system that is out of locks. One that never had any has a single server on
    /// it, which knows what it is doing itself.
    #[tokio::test]
    async fn an_object_is_kept_while_the_lock_cannot_be_had() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (db, bare, object, _) = repository_with_an_orphan(root).await;
        let storage = crate::blob_storage::LocalBlobStorage::new(root.join("blobs"));
        let clean_up = || async {
            let wanted = BTreeSet::from([object.oid.clone()]);
            let run = removal(&db, &storage, &bare).run(wanted, || async {});
            run.await.unwrap()
        };

        let pass = operation_lock::take(root, Subject::MirrorClone(1));
        let pass = pass.await.unwrap();
        let outcome = clean_up().await;
        assert!(outcome.kept[0].reason.contains("mirror"), "{outcome:?}");
        drop(pass);

        #[cfg(unix)]
        {
            operation_lock::faults::refuse(root, libc::ENOLCK);
            let outcome = clean_up().await;
            assert!(outcome.kept[0].reason.contains("lock"), "{outcome:?}");
            operation_lock::faults::refuse(root, libc::EOPNOTSUPP);
            let writer = crate::repo::objects::keep(root, 1).await.unwrap();
            let outcome = clean_up().await;
            assert!(outcome.kept[0].reason.contains("pushed"), "{outcome:?}");
            drop(writer);
        }
        assert_eq!(clean_up().await.deleted, [object.oid.as_str()]);
        #[cfg(unix)]
        operation_lock::faults::clear(root);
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
