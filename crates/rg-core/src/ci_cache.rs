//! CI cache publication across the filesystem and its mutable metadata row.
//!
//! The HTTP runner route and the embedded runner both spool an archive beside
//! `_ci_cache/<repo_id>/`, then hand it to [`publish_from_spool`]. The durable
//! recovery intent must exist before the same-directory rename makes the final
//! request-private path visible: graceful rollback cannot run after `SIGKILL`,
//! and row-driven retention has no other way to discover that path.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use uuid::Uuid;

use rg_process::tool_cache::qualified_ref;

use crate::blob_storage::LocalBlobStorage;

/// Which ref's cache a job reads and writes (card_b7a25458b98b).
///
/// A cache key alone used to be the whole address, per repository: any writer
/// could save `target/` under the key a release job on `main` restores, from a
/// branch protection keeps out of `main`, and the release then built with it.
/// Now every entry belongs to the ref of the pipeline that saved it. A job
/// reads its own ref's entry and falls back to the default branch's, so a new
/// branch still starts warm; it writes only its own. Both executors — the
/// embedded runner and the external runners' HTTP route — address entries
/// through this one type, so they cannot disagree about where a key lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheScope {
    own: String,
    fallback: Option<String>,
}

impl CacheScope {
    /// The scope of a pipeline on `ref_name` in a repository whose default
    /// branch is `default_branch`. A bare name is read as a branch, the way
    /// a manual run spells it.
    pub fn for_pipeline(ref_name: &str, default_branch: &str) -> Self {
        let own = qualified_ref(ref_name);
        let default = format!("refs/heads/{default_branch}");
        let fallback = (default != own).then_some(default);
        Self { own, fallback }
    }

    /// Where a save under `key` goes: this ref's entry, never another's.
    pub fn save_hash(&self, key: &str) -> String {
        scoped_key_hash(&self.own, key)
    }

    /// Where a restore of `key` looks, in order: this ref, then the default
    /// branch.
    pub fn restore_hashes(&self, key: &str) -> Vec<String> {
        std::iter::once(&self.own)
            .chain(self.fallback.as_ref())
            .map(|scope| scoped_key_hash(scope, key))
            .collect()
    }

    /// The qualified ref this job writes into (`refs/heads/...`, `refs/pull/...`,
    /// `refs/tags/...`, `refs/merge-queue/...`).
    pub fn own_scope(&self) -> &str {
        &self.own
    }

    /// Hex-encoded SHA-256 of [`Self::own_scope`], indexed in `ci_cache_entries.scope_hash`.
    pub fn own_scope_hash(&self) -> String {
        scope_digest(&self.own)
    }

    /// Scopes searched on restore, in priority order: this ref, then the
    /// repository's default branch (never wider than simple cache).
    pub fn read_scopes(&self) -> Vec<&str> {
        std::iter::once(self.own.as_str())
            .chain(self.fallback.as_deref())
            .collect()
    }

    /// Row key (`key_hash`) for a protocol-12 versioned cache save under
    /// `(own_scope, version_hash, key)`.
    pub fn save_versioned_hash(&self, version_hash: &str, key: &str) -> String {
        scoped_versioned_key_hash(&self.own, version_hash, key)
    }

    /// Row keys (`key_hash`) searched for an exact protocol-12 versioned cache
    /// hit, in scope order (`own`, then `default_branch`).
    pub fn restore_versioned_hashes(&self, version_hash: &str, key: &str) -> Vec<String> {
        self.read_scopes()
            .into_iter()
            .map(|scope| scoped_versioned_key_hash(scope, version_hash, key))
            .collect()
    }
}

/// Hex-encoded SHA-256 of a qualified ref scope (`refs/heads/main`, etc.).
pub fn scope_digest(scope: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(scope.as_bytes()))
}

/// The row key of `key` under `scope`. The NUL cannot occur in a ref name, so
/// no ref/key pair can be spelled as another.
fn scoped_key_hash(scope: &str, key: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(scope.as_bytes());
    hasher.update([0]);
    hasher.update(key.as_bytes());
    hex::encode(hasher.finalize())
}

/// The row key of a protocol-12 versioned entry under `(scope, version_hash,
/// key)`. NUL cannot appear in a ref name, hex digest, or valid cache key, and
/// a domain prefix separates versioned rows from legacy unversioned ones.
fn scoped_versioned_key_hash(scope: &str, version_hash: &str, key: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"v2\0");
    hasher.update(scope.as_bytes());
    hasher.update([0]);
    hasher.update(version_hash.as_bytes());
    hasher.update([0]);
    hasher.update(key.as_bytes());
    hex::encode(hasher.finalize())
}

/// Result of resolving a protocol-12 versioned cache lookup.
#[derive(Debug, Clone)]
pub struct FoundVersionedCache {
    pub entry: rg_db::entities::ci_cache_entry::Model,
    /// `true` when exact `key` matched; `false` when a `restore-keys` prefix matched.
    pub exact: bool,
    /// Actual stored key of the matched entry.
    pub matched_key: String,
}

/// Look up the best live, non-empty versioned cache entry matching `key` (exact)
/// or any prefix in `restore_keys` (in declared order), searching `scope`'s
/// priority chain (`own`, then `default_branch`).
///
/// Shared by both the HTTP runner route and the embedded runner so lookup order,
/// expiry handling, and path-version isolation cannot diverge.
async fn has_archive(root: &Path, entry: &rg_db::entities::ci_cache_entry::Model) -> Result<bool> {
    let path = recorded_archive(root, entry.repo_id, &entry.file_path)
        .context("invalid cache archive path")?;
    Ok(tokio::fs::try_exists(path).await?)
}

pub async fn find_versioned_cache_entry(
    repo_root: &Path,
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    scope: &CacheScope,
    version_hash: &str,
    key: &str,
    restore_keys: &[String],
) -> Result<Option<FoundVersionedCache>> {
    let now = chrono::Utc::now();
    // 1. Exact key across [own, default].
    for key_hash in scope.restore_versioned_hashes(version_hash, key) {
        let Some(entry) =
            rg_db::ops::ci_retention_ops::find_cache_entry(db, repo_id, &key_hash).await?
        else {
            continue;
        };
        if entry.expires_at <= now
            || holds_nothing(&entry)
            || !has_archive(repo_root, &entry).await?
        {
            continue;
        }
        let matched_key = entry.cache_key.clone().unwrap_or_else(|| key.to_owned());
        return Ok(Some(FoundVersionedCache {
            entry,
            exact: true,
            matched_key,
        }));
    }
    // 2. Prefix keys in declared order, each across [own, default].
    let scope_hashes: Vec<String> = scope.read_scopes().into_iter().map(scope_digest).collect();
    for prefix in restore_keys {
        if prefix.is_empty() {
            continue;
        }
        for scope_hash in &scope_hashes {
            if let Some(entry) = rg_db::ops::ci_retention_ops::find_latest_cache_by_prefix(
                db,
                repo_id,
                scope_hash,
                version_hash,
                prefix,
                now,
                EMPTY_ARCHIVE_BYTES,
            )
            .await?
            {
                if !has_archive(repo_root, &entry).await? {
                    continue;
                }
                let matched_key = entry.cache_key.clone().unwrap_or_default();
                return Ok(Some(FoundVersionedCache {
                    entry,
                    exact: false,
                    matched_key,
                }));
            }
        }
    }
    Ok(None)
}

/// The cache scope of `pipeline_id`, read from its pipeline and repository.
pub async fn scope_of_pipeline(
    db: &rg_db::DatabaseConnection,
    pipeline_id: i64,
) -> Result<CacheScope> {
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(db, pipeline_id)
        .await?
        .with_context(|| format!("pipeline {pipeline_id} not found for its cache scope"))?;
    let repository = rg_db::ops::repo_ops::find_by_id(db, pipeline.repo_id)
        .await?
        .with_context(|| {
            format!(
                "repository {} not found for its cache scope",
                pipeline.repo_id
            )
        })?;
    Ok(CacheScope::for_pipeline(
        &pipeline.ref_name,
        &repository.default_branch,
    ))
}

/// Create a request-private spool beside the cache archive it may become.
///
/// Keeping source and destination in one directory makes publication an atomic
/// rename rather than a copy that can fail halfway across filesystems. The name
/// is also registered with the startup spool sweep.
pub fn spool_in(directory: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new()
        .prefix(crate::staging::CI_CACHE_SPOOL_PREFIX)
        .suffix(crate::staging::CI_CACHE_SPOOL_SUFFIX)
        .tempfile_in(directory)
}

/// The size of an archive without entries: the two blocks that end every one. With
/// one empty file in it it has three.
pub const EMPTY_ARCHIVE_BYTES: i64 = 1024;

/// Whether the archive of `entry` has nothing in it.
///
/// Runners stored such archives for paths that were not there, and old ones still
/// send them. To a job it is no cache: told that there was one, it would leave out
/// the installation that the cache stands for and go on without the files.
pub fn holds_nothing(entry: &rg_db::entities::ci_cache_entry::Model) -> bool {
    is_empty_archive(entry.size)
}

/// [`holds_nothing`] of an archive of `size` bytes that is not stored yet.
pub fn is_empty_archive(size: i64) -> bool {
    size == EMPTY_ARCHIVE_BYTES
}

/// Whether an archive of `size` bytes may be stored under a key whose current
/// entry is `replaced`, against `[limits]`.
///
/// Replacing an entry adds no key and only the difference in bytes, so a
/// refresh at the limit is not refused for room the old archive already holds.
/// With neither ceiling set this asks the database nothing.
async fn refuse_over_budget(
    db: &rg_db::DatabaseConnection,
    repo_id: i64,
    replaced: Option<&rg_db::entities::ci_cache_entry::Model>,
    size: i64,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<()> {
    if let (None, Some(max_entries)) = (replaced, limits.ci_cache_max_entries_per_repo) {
        let (entries, _bytes) = rg_db::ops::ci_retention_ops::repo_cache_usage(db, repo_id).await?;
        if entries >= max_entries {
            // No eviction: the owner cannot list caches, so a key dropped to
            // make room would vanish without a trace. Entries leave on their
            // retention window.
            return Err(crate::error::payload_too_large(format!(
                "the repository already holds the maximum of {max_entries} CI cache entries \
                 ([limits].ci_cache_max_entries_per_repo); older entries leave when their \
                 retention window expires"
            )));
        }
    }
    let held = replaced.map_or(0, |entry| u64::try_from(entry.size).unwrap_or(0));
    let incoming = u64::try_from(size).unwrap_or(0).saturating_sub(held);
    crate::storage_quota::check_room(db, repo_id, incoming, limits)
        .await
        .map_err(crate::storage_quota::QuotaError::into_service_error)
}

/// Publish a complete cache spool and make it the archive its row names.
///
/// Ownership of `spool` transfers only after its final rename succeeds. Every
/// caller therefore gets the same ordering: policy/read preparation, durable
/// intent, final write, metadata, commit marker, intent close. A failed
/// cleanup deliberately leaves the intent behind so recovery can retry after
/// proving the exact `(repo_id, file_path)` has no owner.
///
/// `limits` is checked here rather than by each caller: the HTTP route and the
/// embedded runner both publish through this function, and a check that lived
/// in the route alone let a job on the embedded runner store caches past every
/// ceiling. A refusal drops `spool`, which deletes it.
#[allow(clippy::too_many_arguments)]
pub async fn publish_from_spool(
    db: &rg_db::DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
    key_hash: &str,
    spool: tempfile::TempPath,
    size: i64,
    sha256: &str,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<rg_db::entities::ci_cache_entry::Model> {
    publish_from_spool_with_meta(
        db, repo_root, repo_id, key_hash, spool, size, sha256, limits, None,
    )
    .await
}

/// [`publish_from_spool`] storing optional protocol-12 scope/version/key metadata.
#[allow(clippy::too_many_arguments)]
pub async fn publish_from_spool_with_meta(
    db: &rg_db::DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
    key_hash: &str,
    spool: tempfile::TempPath,
    size: i64,
    sha256: &str,
    limits: &crate::storage_quota::StorageLimits,
    meta: Option<rg_db::ops::ci_retention_ops::CacheKeyMeta<'_>>,
) -> Result<rg_db::entities::ci_cache_entry::Model> {
    publish_cache_for_job(
        db, repo_root, repo_id, key_hash, spool, size, sha256, limits, meta, None,
    )
    .await
    .map(|(entry, _)| entry)
}

/// Returns the winning entry and whether this call published it.
#[allow(clippy::too_many_arguments)]
pub async fn publish_cache_for_job(
    db: &rg_db::DatabaseConnection,
    repo_root: &Path,
    repo_id: i64,
    key_hash: &str,
    spool: tempfile::TempPath,
    size: i64,
    sha256: &str,
    limits: &crate::storage_quota::StorageLimits,
    meta: Option<rg_db::ops::ci_retention_ops::CacheKeyMeta<'_>>,
    job: Option<(i64, i64)>,
) -> Result<(rg_db::entities::ci_cache_entry::Model, bool)> {
    let directory = archive_dir(repo_root, repo_id);
    tokio::fs::create_dir_all(&directory)
        .await
        .with_context(|| {
            format!(
                "failed to create CI cache directory `{}`",
                directory.display()
            )
        })?;

    let policy = rg_db::ops::ci_retention_ops::get_policy(db, repo_id).await?;
    let replaced = rg_db::ops::ci_retention_ops::find_cache_entry(db, repo_id, key_hash).await?;
    if let (Some(_), Some(existing)) = (&meta, &replaced) {
        if existing.expires_at > chrono::Utc::now()
            && !holds_nothing(existing)
            && has_archive(repo_root, existing).await?
        {
            if let Some(job) = job {
                rg_db::ops::ci_retention_ops::check_cache_attempt(db, job).await?;
            }
            return Ok((existing.clone(), false));
        }
    }
    refuse_over_budget(db, repo_id, replaced.as_ref(), size, limits).await?;
    let replaces = replaced.map(|entry| entry.file_path);
    let replaced = replaces
        .as_deref()
        .and_then(|recorded| recorded_archive(repo_root, repo_id, recorded));
    let publication_id = Uuid::new_v4().simple().to_string();
    let archive = directory.join(format!("{key_hash}.{publication_id}.tar"));
    let journal = LocalBlobStorage::new(repo_root.to_path_buf());

    crate::storage_work::recorded(async {
    crate::deletion_recovery::open_cache_creation(&journal, &publication_id, repo_id, &archive)
        .await?;

    if let Err(error) = spool.persist(&archive) {
        crate::deletion_recovery::close(&journal, &publication_id).await;
        return Err(error.error).with_context(|| {
            format!("failed to publish CI cache archive `{}`", archive.display())
        });
    }

    // What this one replaces is declared as well. Once the row names the new
    // archive nobody asks for the old one again, so if it cannot be deleted right
    // after, only this entry finds it.
    let replaced = match replaced {
        Some(path) => match declare_replaced(&journal, repo_id, path).await {
            Ok(replaced) => Some(replaced),
            Err(error) => {
                cleanup_uncommitted(&journal, &publication_id, repo_id, key_hash, &archive).await;
                return Err(error);
            }
        },
        None => None,
    };

    let recorded=rg_db::ops::ci_retention_ops::replace_cache_entry_for_job(
            db,repo_id,key_hash,replaces.as_deref(),archive.to_string_lossy().as_ref(),size,Some(sha256),policy.cache_retention_days,meta,job
        ).await;
    let recorded = match recorded {
        Ok(recorded) => recorded,
        Err(error) => {
            if !crate::deletion_recovery::left_for_recovery(&error, "CI cache", &publication_id) {
                cleanup_uncommitted(&journal, &publication_id, repo_id, key_hash, &archive).await;
                if let Some(replaced) = &replaced {
                    crate::deletion_recovery::close(&journal, &replaced.entry).await;
                }
            }
            return Err(error).context("failed to persist CI cache metadata");
        }
    };

    // Another publication of the same key took the place of the row this one had
    // read, or of this one right after. The row names that one's archive, and this
    // one is in no use any more: it goes the way it does after a failure. Nobody
    // else would find it, for the other one knows only what it has replaced
    // itself (card_b54639cac659).
    if recorded.file_path != archive.to_string_lossy() {
        cleanup_uncommitted(&journal, &publication_id, repo_id, key_hash, &archive).await;
        discard_replaced(&journal, replaced, repo_id, key_hash).await;
        return Ok((recorded,false));
    }

    if let Err(error) = crate::deletion_recovery::mark_committed(&journal, &publication_id).await {
        tracing::warn!(
            repo_id,
            cache_key_hash = key_hash,
            path = %archive.display(),
            error = %format!("{error:#}"),
            "CI cache publication committed, but its recovery entry could not be marked committed"
        );
    }
    crate::deletion_recovery::close(&journal, &publication_id).await;

    discard_replaced(&journal, replaced, repo_id, key_hash).await;

    Ok((recorded,true))
    })
    .await
}

/// The directory under `repo_root` that holds every repository's CI cache.
///
/// This and [`archive_dir`] / [`recorded_archive`] are the one spelling of the
/// layout: the embedded runner, the external runners' HTTP route, retention
/// and repository deletion all address archives through them, so no two of
/// them can disagree about where an archive lives.
pub fn archive_root(repo_root: &Path) -> PathBuf {
    repo_root.join("_ci_cache")
}

/// Where one repository's cache archives live.
pub fn archive_dir(repo_root: &Path, repo_id: i64) -> PathBuf {
    archive_root(repo_root).join(repo_id.to_string())
}

/// The archive a cache row of `repo_id` names, inside that repository's
/// directory and nowhere else.
///
/// A row records the full path it was written under, but that prefix is a
/// spelling of `repo_root` at write time: the embedded runner and the HTTP
/// route spell it differently, and a moved data directory changes it for
/// every row at once. The file name is what identifies the archive. Taking
/// only the name also keeps a row from ever addressing a file outside its
/// repository's directory.
pub fn recorded_archive(repo_root: &Path, repo_id: i64, recorded: &str) -> Option<PathBuf> {
    Path::new(recorded)
        .file_name()
        .map(|name| archive_dir(repo_root, repo_id).join(name))
}

async fn cleanup_uncommitted(
    journal: &LocalBlobStorage,
    publication_id: &str,
    repo_id: i64,
    key_hash: &str,
    archive: &Path,
) {
    match crate::operation_lock::remove_file(archive).await {
        Ok(()) => crate::deletion_recovery::close(journal, publication_id).await,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::deletion_recovery::close(journal, publication_id).await;
        }
        Err(error) => tracing::warn!(
            repo_id,
            cache_key_hash = key_hash,
            path = %archive.display(),
            %error,
            "CI cache publication failed and cleanup could not prove the archive absent; the \
             recovery entry remains"
        ),
    }
}

/// The archive a publication takes the place of, and its journal entry.
struct Replaced {
    path: PathBuf,
    entry: String,
}

/// Declare the archive at `path` before its row stops naming it. Recovery keeps
/// it for as long as a row does.
async fn declare_replaced(
    journal: &LocalBlobStorage,
    repo_id: i64,
    path: PathBuf,
) -> Result<Replaced> {
    let entry = Uuid::new_v4().simple().to_string();
    crate::deletion_recovery::open_cache_creation(journal, &entry, repo_id, &path).await?;
    Ok(Replaced { path, entry })
}

async fn discard_replaced(
    journal: &LocalBlobStorage,
    replaced: Option<Replaced>,
    repo_id: i64,
    key_hash: &str,
) {
    let Some(Replaced { path, entry }) = replaced else {
        return;
    };
    match crate::operation_lock::remove_file(&path).await {
        Ok(()) => crate::deletion_recovery::close(journal, &entry).await,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::deletion_recovery::close(journal, &entry).await;
        }
        Err(error) => tracing::warn!(
            repo_id,
            cache_key_hash = key_hash,
            path = %path.display(),
            %error,
            "superseded CI cache archive not deleted; recovery tries again"
        ),
    }
}

#[cfg(test)]
mod scope_tests {
    use super::CacheScope;

    /// card_b7a25458b98b: a branch never writes where the default branch
    /// reads first, and still reads the default branch's entry second.
    #[test]
    fn a_branch_writes_only_its_own_scope_and_reads_the_default_second() {
        let feature = CacheScope::for_pipeline("refs/heads/feature", "main");
        let main = CacheScope::for_pipeline("refs/heads/main", "main");

        assert_ne!(feature.save_hash("k"), main.save_hash("k"));
        assert_eq!(main.restore_hashes("k"), vec![main.save_hash("k")]);
        assert_eq!(
            feature.restore_hashes("k"),
            vec![feature.save_hash("k"), main.save_hash("k")]
        );
        assert!(!main.restore_hashes("k").contains(&feature.save_hash("k")));
        // A bare branch name is the same scope as its full ref.
        assert_eq!(CacheScope::for_pipeline("main", "main"), main);
        // A pull request's pipeline is its own scope too.
        let pull = CacheScope::for_pipeline("refs/pull/7/head", "main");
        assert_ne!(pull.save_hash("k"), main.save_hash("k"));
        assert_eq!(
            pull.read_scopes(),
            vec!["refs/pull/7/head", "refs/heads/main"]
        );

        // Tags, merge groups, and renamed default branches stay isolated on write
        // and fall back only to the current default branch.
        let tag = CacheScope::for_pipeline("refs/tags/v1.0.0", "main");
        assert_eq!(
            tag.read_scopes(),
            vec!["refs/tags/v1.0.0", "refs/heads/main"]
        );
        assert_ne!(tag.save_hash("k"), main.save_hash("k"));

        let mg = CacheScope::for_pipeline("refs/merge-queue/42", "main");
        assert_eq!(
            mg.read_scopes(),
            vec!["refs/merge-queue/42", "refs/heads/main"]
        );
        assert_ne!(mg.save_hash("k"), main.save_hash("k"));

        let renamed = CacheScope::for_pipeline("refs/heads/trunk", "trunk");
        assert_eq!(renamed.read_scopes(), vec!["refs/heads/trunk"]);
        let feat_after_rename = CacheScope::for_pipeline("refs/heads/feature", "trunk");
        assert_eq!(
            feat_after_rename.read_scopes(),
            vec!["refs/heads/feature", "refs/heads/trunk"]
        );

        // Versioned hashes isolate different path sets under the same key and scope.
        let v1 = "1".repeat(64);
        let v2 = "2".repeat(64);
        assert_ne!(
            main.save_versioned_hash(&v1, "k"),
            main.save_versioned_hash(&v2, "k")
        );
        assert_ne!(main.save_versioned_hash(&v1, "k"), main.save_hash("k"));
    }
}

#[test]
fn cache_default_branch_is_a_short_name_even_when_it_starts_with_refs() {
    let branch = "refs/pull/1/head";
    let main = CacheScope::for_pipeline("refs/heads/refs/pull/1/head", branch);
    assert_eq!(main.read_scopes(), vec!["refs/heads/refs/pull/1/head"]);
    let pr = CacheScope::for_pipeline(branch, branch);
    assert_eq!(
        pr.read_scopes(),
        vec!["refs/pull/1/head", "refs/heads/refs/pull/1/head"]
    );
}
