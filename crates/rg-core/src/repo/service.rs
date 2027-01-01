//! Repository service — business logic for repo creation and access control.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use sea_orm::{ActiveValue::Set, DatabaseConnection};
use std::collections::{HashMap, HashSet};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use rg_db::{
    entities::repository::ActiveModel as RepoActiveModel,
    ops::{administration_ops::Asker, repo_ops, user_ops},
};
use rg_process::directory_name::{self, DirectoryId};

use super::templates;
use crate::audit::AuditEvent;
use crate::blob_storage::{BlobKey, BlobStorage};
use crate::branch_protection::server_side::ServerSideCommitPolicy;
use crate::deletion_recovery::{self, RowDeletion};
use crate::operation_lock::{self, OperationLock, Subject};
use crate::platform::fs::discard_dir;
use crate::storage_work::StorageWork;

/// Largest file body the JSON contents API may write or inline.
pub const MAX_BLOB_API_BYTES: u64 = 5 * 1024 * 1024;

/// One actionable error for a failure to stage a temporary git working tree.
///
/// Creating a repository, editing a file from the web UI and committing a batch
/// of files all clone the repository into a throwaway tree beside it, under
/// `<repo_root>/<owner>/`. That path is generated here and never reaches the
/// caller, so a bare `?` puts an unqualified `os error 13` into the editor's
/// HTTP response.
///
/// Unlike [`path_error`](crate::platform::fs::path_error) the remedy is appended
/// unconditionally: on a permission failure the uid diagnostic says which
/// directory is wrong, but only the storage-root hint says which setting names
/// it.
fn temp_tree_error(what: &str, path: &std::path::Path, error: &std::io::Error) -> anyhow::Error {
    let described = crate::platform::fs::describe_path_error(what, path, error, "");
    anyhow::anyhow!(
        "{described}\n  hint: {}",
        crate::platform::fs::REPO_ROOT_HINT
    )
}

/// Where one server-side commit clones the repository to, and the failure the
/// caller reports when that path cannot be derived.
///
/// The five producers that stage a working tree all reach it through here, so
/// the location and the name are decided once — and `rg_core::staging` owns the
/// name, because [`SiblingSpoolTree::Worktree`](crate::staging::SiblingSpoolTree)
/// is the only thing that will ever recognise one of these again. A tree staged
/// anywhere else is a
/// full clone of the repository that no pass can find after a stop that ran no
/// destructors.
fn stage_worktree_beside(
    what: &str,
    bare_repo: &std::path::Path,
    purpose: crate::staging::WorktreePurpose,
) -> Result<std::path::PathBuf> {
    let tmp = crate::staging::worktree_staging_path(bare_repo, purpose, uuid::Uuid::new_v4())
        // Unreachable through the handlers, which build the path from
        // `repo_root` and the row's own name — but guessing a location the
        // startup sweep does not walk is the defect this replaced, so the
        // caller is told instead.
        .ok_or_else(|| {
            anyhow::anyhow!(
                "cannot stage a {what} beside {}: the repository path is not \
                 `<owner>/<name>.git`",
                bare_repo.display()
            )
        })?;
    std::fs::create_dir_all(&tmp).map_err(|error| temp_tree_error(what, &tmp, &error))?;
    Ok(tmp)
}

/// Own one throwaway Git worktree until its complete synchronous phase ends.
///
/// A cancelled waiter does not stop `spawn_blocking`. Keeping the path in the
/// closure through this guard makes cleanup travel with the work instead of
/// living in an async tail that cancellation can skip.
struct StagedWorktree {
    what: &'static str,
    path: std::path::PathBuf,
}

impl StagedWorktree {
    fn new(
        what: &'static str,
        bare_repo: &std::path::Path,
        purpose: crate::staging::WorktreePurpose,
    ) -> Result<Self> {
        Ok(Self {
            what,
            path: stage_worktree_beside(what, bare_repo, purpose)?,
        })
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for StagedWorktree {
    fn drop(&mut self) {
        discard_dir(self.what, &self.path);
    }
}

/// Options for repository creation (aligned with Gitea's CreateRepoOption).
#[derive(Debug, Clone)]
pub struct CreateRepoOptions {
    /// Who asks, to be asked for their right in the organization once more by the
    /// transaction that writes the row. `None` is the server's own word.
    pub by: Option<i64>,
    pub owner_id: i64,
    pub name: String,
    pub description: Option<String>,
    pub is_private: bool,
    pub org_id: Option<i64>,
    /// Default branch name (default: "main")
    pub default_branch: Option<String>,
    /// Whether to auto-initialize the repo with initial files
    pub auto_init: bool,
    /// .gitignore template key (e.g., "go", "rust")
    pub gitignores: Option<String>,
    /// LICENSE template key (e.g., "mit", "apache-2.0")
    pub license: Option<String>,
    /// README template key (e.g., "default")
    pub readme: Option<String>,
    /// Default issue label set (e.g., "default", "scrum", "none")
    pub issue_labels: Option<String>,
    /// Owner's display name for license substitution
    pub owner_display_name: String,
    /// Git author name used for auto-initialization commits.
    pub git_author_name: Option<String>,
    /// Git author email used for auto-initialization commits.
    pub git_author_email: Option<String>,
}

// ── Denied-permission cache (5s TTL) ──────────────────────────────────────────

const PERM_CACHE_TTL: Duration = Duration::from_secs(5);

/// Permission cache key: (database instance, repo_id, actor_id, for_write).
/// for_write=false → read check, for_write=true → write check.
///
/// `repo_id` and `actor_id` are only unique *within* one database, so the
/// instance has to be part of the key — see [`PermCache`].
type PermKey = (rg_db::InstanceId, i64, Option<i64>, bool);
type PermEntry = Instant;

/// Only denied permission decisions are cached, with a 5s TTL, keyed by
/// `(database instance, repo_id, actor_id, for_write)`.
///
/// The instance component is what keeps the cache honest when a process talks
/// to more than one database. A server talks to exactly one, but every test
/// opens its own, and each of those starts its autoincrement ids at 1 — so
/// `(repo 1, user 2, read)` is a different question in each database and the
/// answers are frequently opposite. Keyed on ids alone, one test's correct
/// "outsider may not read repo 1" answered another test's "collaborator may
/// read repo 1" with a 403, and vice versa, for as long as the TTL held.
///
/// Positive results are deliberately never stored: an in-flight lookup could
/// otherwise repopulate a grant after invalidation, and invalidation cannot
/// reach other pools or processes using the same database. Repeated refusals
/// remain cheap; a grant made through another pool can be delayed up to the TTL.
/// A current repository model remains the caller's responsibility.
///
/// Production uses a single process-global instance (`perm_cache()`), but the
/// type is standalone so the invalidation logic can be unit-tested against a
/// private, hermetic instance instead of racing on the shared global static —
/// the whole test suite compiles into one binary, so any test that clears the
/// global mid-flight would otherwise flake the cache unit tests.
#[derive(Default)]
struct PermCache {
    entries: RwLock<PermEntries>,
}

/// The cached decisions plus the bookkeeping for their amortized expiry.
#[derive(Default)]
struct PermEntries {
    map: HashMap<PermKey, PermEntry>,
    /// When `set` last swept expired entries out of `map`; `None` before the
    /// first sweep.
    last_sweep: Option<Instant>,
}

impl PermCache {
    fn check(
        &self,
        instance: rg_db::InstanceId,
        repo_id: i64,
        actor_id: Option<i64>,
        for_write: bool,
    ) -> Option<bool> {
        let cache = self.entries.read().unwrap_or_else(|e| e.into_inner());
        cache
            .map
            .get(&(instance, repo_id, actor_id, for_write))
            .filter(|ts| ts.elapsed() < PERM_CACHE_TTL)
            .map(|_| false)
    }

    fn set(
        &self,
        instance: rg_db::InstanceId,
        repo_id: i64,
        actor_id: Option<i64>,
        for_write: bool,
        value: bool,
    ) {
        self.set_at(
            instance,
            repo_id,
            actor_id,
            for_write,
            value,
            Instant::now(),
        );
    }

    /// [`Self::set`] on an explicit clock, so the sweep throttle is testable
    /// without sleeping through a TTL.
    fn set_at(
        &self,
        instance: rg_db::InstanceId,
        repo_id: i64,
        actor_id: Option<i64>,
        for_write: bool,
        value: bool,
        now: Instant,
    ) {
        let mut cache = self.entries.write().unwrap_or_else(|e| e.into_inner());
        let key = (instance, repo_id, actor_id, for_write);
        if value {
            // A successful check can discard an old refusal, but can never
            // give a later request authority without reading the database.
            cache.map.remove(&key);
            return;
        }
        // Expired entries are swept out at most once per TTL, not on every
        // miss. The sweep is O(entries) under the exclusive lock, and running
        // it on each `set` made k misses inside one TTL window cost O(k²) —
        // every concurrent permission check queued behind it. Between sweeps an
        // expired entry is merely dead weight: `check` already refuses it.
        //
        // This also reaps the entries of databases that are gone entirely: a
        // test's database dies with its test, and nothing would otherwise
        // invalidate what it left here before the process exits.
        let due = cache
            .last_sweep
            .is_none_or(|last| now.saturating_duration_since(last) >= PERM_CACHE_TTL);
        if due {
            cache
                .map
                .retain(|_, ts| now.saturating_duration_since(*ts) < PERM_CACHE_TTL);
            cache.last_sweep = Some(now);
        }
        cache.map.insert(key, now);
    }

    /// Drop the cached read+write decisions for a specific user on a repo.
    fn invalidate_user(&self, instance: rg_db::InstanceId, repo_id: i64, user_id: i64) {
        let mut cache = self.entries.write().unwrap_or_else(|e| e.into_inner());
        cache.map.remove(&(instance, repo_id, Some(user_id), false));
        cache.map.remove(&(instance, repo_id, Some(user_id), true));
    }

    /// Drop every cached entry belonging to a repo.
    fn invalidate_repo(&self, instance: rg_db::InstanceId, repo_id: i64) {
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .retain(|(inst, rid, _, _), _| (*inst, *rid) != (instance, repo_id));
    }

    /// Drop every entry belonging to one database.
    fn invalidate_all(&self, instance: rg_db::InstanceId) {
        self.entries
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .retain(|(inst, _, _, _), _| *inst != instance);
    }
}

static PERM_CACHE: OnceLock<PermCache> = OnceLock::new();

fn perm_cache() -> &'static PermCache {
    PERM_CACHE.get_or_init(PermCache::default)
}

fn check_perm_cache(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: Option<i64>,
    for_write: bool,
) -> Option<bool> {
    let instance = rg_db::instance_id(db)?;
    perm_cache().check(instance, repo_id, actor_id, for_write)
}

fn set_perm_cache(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: Option<i64>,
    for_write: bool,
    value: bool,
) {
    // No identity, no caching: an unidentifiable handle (mock/disconnected)
    // must not share a key space with a real database.
    if let Some(instance) = rg_db::instance_id(db) {
        perm_cache().set(instance, repo_id, actor_id, for_write, value);
    }
}

/// Invalidate cached read+write permission for a specific user on a repo.
///
/// Call after a collaborator is added/updated/removed so newly granted access
/// does not wait for a previous refusal's TTL. Revocations never rely on this.
///
/// `db` selects whose entries to drop: the cache is keyed per database
/// instance, so an invalidation reaches the database it is handed and no other.
/// A server has exactly one, so there it drops what it always dropped.
pub fn invalidate_perm_cache_user(db: &DatabaseConnection, repo_id: i64, user_id: i64) {
    if let Some(instance) = rg_db::instance_id(db) {
        perm_cache().invalidate_user(instance, repo_id, user_id);
    }
}

/// Invalidate every cached permission entry for a repo (e.g. owner transfer
/// or deletion, which changes who can read/write).
pub fn invalidate_perm_cache_repo(db: &DatabaseConnection, repo_id: i64) {
    if let Some(instance) = rg_db::instance_id(db) {
        perm_cache().invalidate_repo(instance, repo_id);
    }
}

/// Clear the permission cache for one database. Used for org/team membership
/// changes that can affect access across many repositories at once.
pub fn invalidate_perm_cache_all(db: &DatabaseConnection) {
    if let Some(instance) = rg_db::instance_id(db) {
        perm_cache().invalidate_all(instance);
    }
}

/// Resolve an "owner" string to either a user ID or an org ID.
/// Returns (owner_id, org_id, owner_name_for_path).
/// - If owner is a username: returns (user_id, None, username)
/// - If owner is an org name: returns (org_owner_id, Some(org_id), org_name)
async fn resolve_owner(db: &DatabaseConnection, owner: &str) -> Result<(i64, Option<i64>, String)> {
    // Try user first. An account already claimed for retirement is not a
    // namespace anything may still enter — and `repositories.owner_id` cascades
    // on its deletion, so a repository admitted here would be destroyed rather
    // than orphaned (card_da1abc6074ac).
    if let Some(user) = user_ops::find_active_by_username(db, owner).await? {
        return Ok((user.id, None, user.username.clone()));
    }

    // Try organization. An organization already claimed for retirement is not a
    // namespace anything may still enter, so it resolves like a name that is
    // not there — the alternative is admitting a repository whose owner is
    // being deleted out from under it (card_b6dd1fb60659).
    if let Some(org) = rg_db::ops::org_ops::find_active_org_by_name(db, owner).await? {
        return Ok((org.owner_id, Some(org.id), org.name.clone()));
    }

    // The owner name is client input (a repo's target namespace), so naming one
    // that does not exist is a bad request, not a failed query.
    Err(crate::error::invalid_request(format!(
        "owner '{owner}' not found (neither user nor organization)"
    )))
}

/// Whether a freshly-committed repository row is still allowed to exist in the
/// namespace it named.
///
/// Both claims have to be re-read, not just the organization's. Every
/// repository row carries a user in `owner_id` — an organization's repositories
/// keep the organization's owner there — and that column is declared
/// `REFERENCES users(id) ON DELETE CASCADE`, so an account deletion that
/// finishes after this row commits does not merely orphan it, it *destroys* it:
/// the Git tree, the blob prefixes, the CI cache and the registry data stay
/// live with no row left naming them and no sweep that walks them
/// (card_da1abc6074ac).
///
/// `Err` is the reason the caller must undo itself with — a conflict when a
/// claim is in place, the read failure itself when the database could not
/// answer. An unanswerable read is deliberately not treated as "still open":
/// the whole point of the check is that guessing here costs bytes nothing can
/// reach.
///
/// `undone` names what the caller took back, so the two new-publication paths —
/// a creation and a fork — say what actually happened to the repository instead
/// of one of them borrowing the other's word for it. Transfer makes this
/// decision inside `repo_ops::transfer_owner`; checking it again after commit
/// would race a deleter that is already entitled to consume the moved bytes.
async fn namespace_still_accepts_repository(
    db: &DatabaseConnection,
    owner_id: i64,
    org_id: Option<i64>,
    path_prefix: &str,
    name: &str,
    undone: &str,
) -> Result<()> {
    if !user_ops::user_namespace_is_open(db, owner_id).await? {
        return Err(crate::error::conflict(format!(
            "the account owning '{path_prefix}' is being deleted; repository '{name}' was {undone}"
        )));
    }
    if let Some(org_id) = org_id {
        if !rg_db::ops::org_ops::org_is_active(db, org_id).await? {
            return Err(crate::error::conflict(format!(
                "organization '{path_prefix}' is being deleted; repository '{name}' was {undone}"
            )));
        }
    }
    Ok(())
}

/// Resolve the namespace a repository row lives under — its directory on disk
/// and the `<owner>` half of every `<owner>/<name>` the server renders.
///
/// `owner_id` alone is not enough: organization repositories retain the
/// organization's owner there, while their directory lives under the
/// organization name. Keeping this resolution next to create/delete prevents
/// the two lifecycle ends from deriving different paths.
///
/// Public because it is the *only* answer to "what is this repository called":
/// `pull_request::service::repository_namespace` is the model-taking spelling of
/// this same function, and `rg_ci` needs it to fill the `github.repository`
/// expression context.
pub async fn repository_namespace_name(
    db: &DatabaseConnection,
    owner_id: i64,
    org_id: Option<i64>,
) -> Result<String> {
    if let Some(org_id) = org_id {
        return rg_db::ops::org_ops::get_org(db, org_id)
            .await?
            .map(|org| org.name)
            .context("repository organization not found");
    }

    user_ops::find_by_id(db, owner_id)
        .await?
        .map(|user| user.username)
        .context("repository owner not found")
}

/// Return the database-backed `<owner>/<name>` identity of a repository.
///
/// The namespace must not be inferred from `owner_id` or a checkout path: an
/// organization repository keeps the organization's owner in `owner_id`, while
/// its public and on-disk namespace is the organization name.
pub async fn repository_identity(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<(String, String)> {
    let repository = repo_ops::find_by_id(db, repo_id)
        .await?
        .context("repository no longer exists")?;
    let owner = repository_namespace_name(db, repository.owner_id, repository.org_id).await?;
    Ok((owner, repository.name))
}

/// Under which `<owner>/<name>` repository `repo_id` is now, and `None` when it is
/// deleted. For whoever works on it longer than one request takes: it may be
/// renamed meanwhile, and the next repository can take the name.
pub async fn current_address(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Option<(String, String)>> {
    let repository = repo_ops::find_by_id(db, repo_id).await?;
    let Some(repository) = repository.filter(|repository| repository.deleted_at.is_none()) else {
        return Ok(None);
    };
    let owner = repository_namespace_name(db, repository.owner_id, repository.org_id).await?;
    Ok(Some((owner, repository.name)))
}

/// Where a repository keeps what it stores, for as long as this is held.
pub struct StorageInPlace {
    /// Shared with others who work on what the repository stores. Whoever wants
    /// to move or delete the repository is refused.
    pub lock: OperationLock,
    pub owner: String,
    pub name: String,
}

/// Keep repository `repo_id` where it is, and answer where that is. Refused as a
/// conflict while it is being moved, deleted or imported into.
///
/// For whoever moves or deletes bytes that are stored under `<owner>/<name>`. The
/// name a request came with can be another repository's by now.
pub async fn keep_storage_in_place(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
) -> Result<StorageInPlace> {
    let lock = operation_lock::share(repo_root, Subject::Repository(repo_id)).await?;
    storage_under(db, repo_id, lock).await
}

/// [`keep_storage_in_place`] for bytes that have arrived and are about to be
/// stored. A rename under way is waited for, and what takes longer refuses them
/// as [`RepositoryInUse`](operation_lock::RepositoryInUse).
///
/// Whoever works under the repository's lock already, as an import does, stores
/// under that one, and whatever else it holds: asking for another would refuse it
/// because of itself.
pub async fn keep_storage_for_upload(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
) -> Result<StorageInPlace> {
    let held = operation_lock::held_on(Subject::Repository(repo_id));
    let lock = match held.and_then(|_| operation_lock::held()) {
        Some(lock) => lock,
        None => operation_lock::share_for_upload(repo_root, repo_id).await?,
    };
    storage_under(db, repo_id, lock).await
}

/// Run `operation`, which writes to `repo_path`, while repository `repo_id` stays there.
///
/// The path was made from the name the repository had when the request came. There is
/// no repository, as at any address without one, once it has another name.
///
/// This comes before [`Subject::Objects`], as for a push.
pub(crate) async fn while_in_place<T>(
    db: &DatabaseConnection,
    repo_path: &std::path::Path,
    repo_id: i64,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let repo_root = super::objects::root_of(repo_path)?;
    let place = keep_storage_for_upload(db, repo_root, repo_id).await?;
    let stays = std::path::Path::new(&place.owner).join(format!("{}.git", place.name));
    // The request may spell the name in another case, and no two differ in that alone.
    let asked = repo_path.strip_prefix(repo_root)?;
    if !asked.as_os_str().eq_ignore_ascii_case(&stays) {
        return Err(crate::error::not_found("repository"));
    }
    place.lock.scope(operation).await
}

/// [`keep_storage_for_upload`] for a large file, an LFS object or a layer of an
/// image. None of the repository is deleted either while this is held
/// ([`super::objects`]): what is stored may be there already, and about to go as
/// unused. Waited for a while, and refused as [`crate::error::TryAgain`].
///
/// A merge keeps the objects already when it takes over those of a fork. They are
/// not asked for twice.
pub async fn keep_objects_for_upload(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
) -> Result<StorageInPlace> {
    let mut place = keep_storage_for_upload(db, repo_root, repo_id).await?;
    if operation_lock::held_on(Subject::Objects(repo_id)).is_some() {
        // `place.lock` was taken under it, or is it.
        return Ok(place);
    }
    let objects = super::objects::keep(repo_root, repo_id);
    // Taken under the first, which it holds along.
    place.lock = place.lock.scope(objects).await?;
    Ok(place)
}

async fn storage_under(
    db: &DatabaseConnection,
    repo_id: i64,
    lock: OperationLock,
) -> Result<StorageInPlace> {
    // The process that held the lock before may have died with the commit of a
    // rename under way: wait for the address it leaves.
    let repository = rg_db::read_decided::<rg_db::entities::repository::Entity>(db, repo_id)
        .await?
        .filter(|repository| repository.deleted_at.is_none())
        .ok_or_else(|| crate::error::not_found("repository"))?;
    let owner = repository_namespace_name(db, repository.owner_id, repository.org_id).await?;
    Ok(StorageInPlace {
        lock,
        owner,
        name: repository.name,
    })
}

/// Find a repository by owner name (user or org) and repo name.
///
/// The two branches are two namespaces, not two ways of spelling one. A
/// username resolves to the *personal* namespace only: an organization's
/// repository is stored under `owner_id = org.owner_id` (see [`resolve_owner`]),
/// so looking it up by `owner_id` alone answered `/{org-owner}/{repo}` with the
/// organization's repository as well (card_92019cc97dcd).
pub async fn find_repo_by_owner_name(
    db: &DatabaseConnection,
    owner: &str,
    repo_name: &str,
) -> Result<Option<rg_db::entities::repository::Model>> {
    Ok(find_repo_and_namespace_by_owner_name(db, owner, repo_name)
        .await?
        .map(|(repository, _)| repository))
}

/// [`find_repo_and_namespace_by_owner_name`] for a client that cannot spell the
/// address the way its rows do: the exact spelling first, then the owner and
/// repository whose folded names match.
///
/// Docker refuses an upper-case letter anywhere in an image path, so for
/// `Zubrenok/MyApp` the registry is only ever asked for `zubrenok/myapp`
/// (card_7383819049c9). Only the registry resolves this way: everywhere else a
/// durable path is still built from the request (`<owner>/<repo>.git`), and a
/// case-folded resolution there would point at a directory that does not
/// exist. The caller builds keys from the returned spellings, never from the
/// request's. A twin that predates the case rules holds no folded key, so the
/// fold reaches the older of the pair and the twin stays reachable by its
/// exact spelling.
pub async fn find_repo_and_namespace_for_registry(
    db: &DatabaseConnection,
    owner: &str,
    repo_name: &str,
) -> Result<Option<(rg_db::entities::repository::Model, String)>> {
    if let Some(found) = find_repo_and_namespace_by_owner_name(db, owner, repo_name).await? {
        return Ok(Some(found));
    }
    let Some((kind, holder_id)) =
        rg_db::ops::owner_name_ops::find_holder_in_any_case(db, owner).await?
    else {
        return Ok(None);
    };
    let (owner_id, org_id, owner_name) = if kind == "org" {
        let Some(org) = rg_db::ops::org_ops::get_org(db, holder_id).await? else {
            return Ok(None);
        };
        (org.owner_id, Some(org.id), org.name)
    } else {
        let Some(user) = user_ops::find_by_id(db, holder_id).await? else {
            return Ok(None);
        };
        (user.id, None, user.username)
    };
    Ok(
        repo_ops::find_in_namespace_by_name_key(db, owner_id, org_id, repo_name)
            .await?
            .map(|repository| (repository, owner_name)),
    )
}

/// [`find_repo_by_owner_name`], plus the owner's name as its row spells it.
///
/// An address resolves only by the exact spelling its rows carry, on every
/// backend (card_3b3d49c60ab1). SQLite and PostgreSQL compare names that way;
/// MySQL's default collation does not, and there `alice/myrepo` used to find
/// `Alice/MyRepo` while some forty call sites went on to build
/// `<owner>/<repo>.git`, LFS keys and staging paths from the request — a path
/// that does not exist, or a second copy of the data under another prefix.
/// Refusing the other spelling here, once, makes the request's spelling the
/// row's for every caller that got an answer, including the ones not yet
/// written. The lookups below still run on the column's collation; the
/// comparison after them is what holds on all three.
///
/// A client that cannot spell the address as the rows do — docker, which
/// lowercases image paths — goes through
/// [`find_repo_and_namespace_for_registry`] and builds keys from the spellings
/// it returns.
pub async fn find_repo_and_namespace_by_owner_name(
    db: &DatabaseConnection,
    owner: &str,
    repo_name: &str,
) -> Result<Option<(rg_db::entities::repository::Model, String)>> {
    // Try as user
    if let Some(user) = user_ops::find_by_username(db, owner)
        .await?
        .filter(|user| user.username == owner)
    {
        return Ok(
            repo_ops::find_personal_by_owner_and_name(db, user.id, repo_name)
                .await?
                .map(|repository| (repository, user.username)),
        );
    }

    // Try as organization
    if let Some(org) = rg_db::ops::org_ops::get_org_by_name(db, owner)
        .await?
        .filter(|org| org.name == owner)
    {
        return Ok(repo_ops::find_by_org_and_name(db, org.id, repo_name)
            .await?
            .map(|repository| (repository, org.name)));
    }

    Ok(None)
}

/// The repository a renamed or transferred one's old address `owner/repo_name`
/// leads to, with the name of the namespace it lives in now
/// (card_e83bf21a5e5b).
///
/// `None` whenever a live repository answers at that address — it owns the
/// address, and a redirect never shadows it — and whenever nothing was ever
/// moved out of it. Access is the caller's question: a redirect must not tell
/// anyone the new name of a repository they could not read.
pub async fn find_renamed_repo(
    db: &DatabaseConnection,
    owner: &str,
    repo_name: &str,
) -> Result<Option<(rg_db::entities::repository::Model, String)>> {
    use rg_db::ops::repo_redirect_ops::{self, Namespace};

    if find_repo_by_owner_name(db, owner, repo_name)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let namespace = if let Some(user) = user_ops::find_by_username(db, owner).await? {
        Namespace::User(user.id)
    } else if let Some(org) = rg_db::ops::org_ops::get_org_by_name(db, owner).await? {
        Namespace::Org(org.id)
    } else {
        return Ok(None);
    };
    let Some(target) = repo_redirect_ops::target(db, namespace, repo_name).await? else {
        return Ok(None);
    };
    let owner_name = match target.org_id {
        Some(org_id) => rg_db::ops::org_ops::get_org(db, org_id)
            .await?
            .map(|org| org.name),
        None => user_ops::find_by_id(db, target.owner_id)
            .await?
            .map(|user| user.username),
    };
    Ok(owner_name.map(|owner_name| (target, owner_name)))
}

/// Refuse `name` if it is already taken in the namespace it is being claimed
/// in — `Some(org_id)` for an organization, `None` for `owner_id`'s personal
/// account.
///
/// One helper rather than a copy per call site, because the check is the part
/// that has to know which namespace it is asking about: `create_repo_with_opts`,
/// `fork_repo` and `transfer_repo` each asked `find_by_owner_and_name(owner_id,
/// name)`, which for an organization is *its owner's* account. That found the
/// repository being transferred as its own destination collision, so a
/// repository could be moved into an organization but never back out
/// (card_92019cc97dcd).
///
/// `taken_message` is the caller's, because the three sites answer the same
/// refusal in their own words ("already exists", "…in your account", "…at
/// destination") and those wordings are what their tests read.
///
/// The refusal is a [`Conflict`](crate::error::Conflict), not an
/// [`InvalidRequest`](crate::error::InvalidRequest): the name is well-formed
/// and the request is correct — an existing repository refuses it, and only
/// deleting or renaming that repository changes the answer. Same reading as
/// `label '…' already exists in this repository` and the taken-username branch
/// of registration.
///
/// `except_repo_id` is the repository the name is being claimed *for*, when one
/// already exists — a transfer moves a row rather than adding one, and a row
/// never collides with itself.
async fn ensure_repo_name_free(
    db: &DatabaseConnection,
    owner_id: i64,
    org_id: Option<i64>,
    name: &str,
    except_repo_id: Option<i64>,
    taken_message: &str,
) -> Result<()> {
    let occupies = |found: Option<rg_db::entities::repository::Model>| {
        found.filter(|repo| Some(repo.id) != except_repo_id)
    };

    // In any case: `payments` next to `Payments` is one name to a reader and
    // to a lowercasing client (card_552648b36416). This is the friendly first
    // answer; the guarantee is the folded unique key
    // (`m20261014_000004_repositories_name_fold_case`).
    let taken = repo_ops::find_in_namespace_in_any_case(db, owner_id, org_id, name).await?;
    if taken.into_iter().any(|repo| occupies(Some(repo)).is_some()) {
        return Err(crate::error::conflict(taken_message.to_string()));
    }

    Ok(())
}

/// Check whether `actor_id` (None = anonymous) can read the given repo.
/// Use this when you already have the repo model to avoid duplicate queries.
/// Takes into account: public repos, private repos (owner + collaborators + org members).
pub async fn can_read_repo(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    actor_id: Option<i64>,
) -> Result<bool> {
    if !repo.is_private {
        return Ok(true);
    }

    // Cache repeated refusals only; an allowed request must re-read grants.
    if let Some(cached) = check_perm_cache(db, repo.id, actor_id, false) {
        return Ok(cached);
    }

    let result = match actor_id {
        Some(id) => {
            if owns_personally(repo, id) {
                true
            } else {
                let perm =
                    rg_db::ops::repo_collaborator_ops::get_permission(db, repo.id, id).await?;
                if perm.is_some() {
                    true
                } else if let Some(org_id) = repo.org_id {
                    rg_db::ops::org_ops::is_org_member(db, org_id, id).await?
                } else {
                    false
                }
            }
        }
        None => false,
    };

    set_perm_cache(db, repo.id, actor_id, false, result);
    Ok(result)
}

/// Whether `actor_id` owns `repo` *as a personal repository*.
///
/// `repositories.owner_id` names an account on every row, but it is a grant
/// only in the personal namespace. An organization repository carries the
/// organization's owner there (see [`resolve_owner`]), and that account's
/// rights over it come from the organization's membership roles, teams and
/// collaborator rows like everybody else's. Read as a grant on an organization
/// repository, the column kept a creator removed from the organization in
/// full control of every repository in it (security audit PR #11). Every
/// predicate here asks this instead of comparing the column.
fn owns_personally(repo: &rg_db::entities::repository::Model, actor_id: i64) -> bool {
    repo.org_id.is_none() && repo.owner_id == actor_id
}

/// Which of `user_ids` [`can_read_repo`] would let read `repo` — the same
/// decision, taken for a page of people in at most two statements instead of
/// up to two per person.
///
/// Kept beside [`can_read_repo`] on purpose: the rules are the same four
/// (public, owner, collaborator, member of the owning organisation) and have
/// to stay the same four. `readers_among_agrees_with_can_read_repo` holds them
/// together over every kind of account the single check distinguishes.
///
/// The permission cache is neither read nor filled: a fan-out asks about each
/// subscriber once, so a cache entry would serve nobody, and filling hundreds
/// of them would only cost the next sweep.
pub async fn readers_among(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    user_ids: &[i64],
) -> Result<std::collections::HashSet<i64>> {
    if !repo.is_private {
        return Ok(user_ids.iter().copied().collect());
    }
    let mut readers: std::collections::HashSet<i64> = user_ids
        .iter()
        .copied()
        .filter(|id| owns_personally(repo, *id))
        .collect();
    let rest: Vec<i64> = user_ids
        .iter()
        .copied()
        .filter(|id| !readers.contains(id))
        .collect();
    readers
        .extend(rg_db::ops::repo_collaborator_ops::collaborators_among(db, repo.id, &rest).await?);
    if let Some(org_id) = repo.org_id {
        let rest: Vec<i64> = rest
            .into_iter()
            .filter(|id| !readers.contains(id))
            .collect();
        readers.extend(rg_db::ops::org_ops::members_among(db, org_id, &rest).await?);
    }
    Ok(readers)
}

/// May a deploy key with this row open `repo_id` for reading, or for writing?
///
/// A deploy key belongs to exactly one repository and writes only when it was
/// not added read-only. Both SSH doors ask it — `git-upload-pack` /
/// `git-receive-pack` and `git-lfs-authenticate` — and the LFS HTTP side asks it
/// again when the URL a deploy key was issued is redeemed, so it is written once.
pub fn deploy_key_permits(
    key: &rg_db::entities::deploy_key::Model,
    repo_id: i64,
    write: bool,
) -> bool {
    key.repo_id == repo_id && (!write || !key.read_only)
}

/// Check whether `actor_id` can write to the given repo.
/// Use this when you already have the repo model to avoid duplicate queries.
/// Owner always has write. Collaborators with "write" or "admin" can write.
/// Org admins/members with write team permission can write.
pub async fn can_write_repo(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    actor_id: Option<i64>,
) -> Result<bool> {
    // Write refusals have their own key; positive decisions are never cached.
    if let Some(cached) = check_perm_cache(db, repo.id, actor_id, true) {
        return Ok(cached);
    }

    let result = can_write_repo_uncached(db, repo, actor_id).await?;
    set_perm_cache(db, repo.id, actor_id, true, result);
    Ok(result)
}

/// Check the grants in the caller's transaction even if a request has cached them.
pub(crate) async fn can_write_repo_uncached(
    db: &impl sea_orm::ConnectionTrait,
    repo: &rg_db::entities::repository::Model,
    actor_id: Option<i64>,
) -> Result<bool> {
    let result = match actor_id {
        Some(id) => {
            if owns_personally(repo, id) {
                true
            } else {
                let perm =
                    rg_db::ops::repo_collaborator_ops::get_permission(db, repo.id, id).await?;
                let can_write_collab = matches!(perm.as_deref(), Some("write") | Some("admin"));
                if can_write_collab {
                    true
                } else if let Some(org_id) = repo.org_id {
                    if let Some(member) =
                        rg_db::ops::org_ops::find_org_member(db, org_id, id).await?
                    {
                        if member.role == "owner" || member.role == "admin" {
                            true
                        } else {
                            rg_db::ops::org_ops::is_member_of_write_team(db, org_id, id).await?
                        }
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        }
        None => false,
    };

    Ok(result)
}

/// Check whether `actor_id` can write to `repo` directly against `db` (a
/// connection or an active transaction), bypassing the process-local
/// permission cache.
///
/// Used inside write transactions after locking the repository (and its
/// organization, when any) so a concurrent revocation cannot race past an
/// earlier HTTP permission check.
pub async fn can_write_repo_in<C: sea_orm::ConnectionTrait>(
    db: &C,
    repo: &rg_db::entities::repository::Model,
    actor_id: i64,
) -> Result<bool> {
    if owns_personally(repo, actor_id) {
        return Ok(true);
    }
    let perm = rg_db::ops::repo_collaborator_ops::get_permission(db, repo.id, actor_id).await?;
    if matches!(perm.as_deref(), Some("write" | "admin")) {
        return Ok(true);
    }
    if let Some(org_id) = repo.org_id {
        let level =
            rg_db::ops::org_ops::level_through_org(db, org_id, actor_id, Default::default())
                .await?;
        return Ok(matches!(level, Some("write" | "admin")));
    }
    Ok(false)
}

/// Sentinel returned when `repo.org_id` changed between pre-reading it outside
/// the transaction and locking the repository row inside the transaction.
#[derive(Debug)]
pub(crate) struct RepoOrgChanged;

impl std::fmt::Display for RepoOrgChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("repository organization changed while acquiring lock")
    }
}

impl std::error::Error for RepoOrgChanged {}

#[cfg(test)]
pub(crate) type AfterWriteCheckHook = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

#[cfg(test)]
tokio::task_local! {
    static AFTER_WRITE_CHECK_HOOK: AfterWriteCheckHook;
}

#[cfg(test)]
pub(crate) async fn with_after_write_check_hook<F, T>(hook: AfterWriteCheckHook, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    AFTER_WRITE_CHECK_HOOK.scope(hook, fut).await
}

#[cfg(test)]
async fn run_after_write_check_hook() {
    let hook = AFTER_WRITE_CHECK_HOOK.try_with(std::sync::Arc::clone).ok();
    if let Some(hook) = hook {
        hook().await;
    }
}

/// Lock the repository (and its organization, when any) and re-check write
/// access directly inside `txn`, bypassing the process-local permission cache.
///
/// Lock order: `organization → repository → grant`. Calling this before
/// `hold_milestone`, issue/PR row lock, and label row locks keeps the order
/// strictly aligned with `left_access::lower_permission` /
/// `remove_collaborator` / org membership revocations and
/// `label::service::delete_label`.
pub(crate) async fn lock_repo_and_require_write(
    txn: &sea_orm::DatabaseTransaction,
    repo_id: i64,
    locked_org_id: Option<i64>,
    actor_id: i64,
    reason: &'static str,
) -> Result<()> {
    use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _, QuerySelect as _};

    if let Some(org_id) = locked_org_id {
        rg_db::ops::org_ops::lock_org(txn, org_id).await?;
    }
    rg_db::ops::administration_ops::lock_repository(txn, repo_id).await?;
    rg_db::ops::administration_ops::lock_grant(txn, repo_id, actor_id).await?;

    let repo = rg_db::entities::repository::Entity::find_by_id(repo_id)
        .filter(rg_db::entities::repository::Column::DeletedAt.is_null())
        .lock_exclusive()
        .one(txn)
        .await
        .context("db: read repository inside write transaction")?;
    let Some(repo) = repo else {
        return Err(crate::error::forbidden(reason));
    };
    if repo.org_id != locked_org_id {
        return Err(RepoOrgChanged.into());
    }
    if !can_write_repo_in(txn, &repo, actor_id).await? {
        return Err(crate::error::forbidden(reason));
    }
    #[cfg(test)]
    run_after_write_check_hook().await;
    Ok(())
}

/// Check whether an actor may administer repository-scoped credentials and settings.
pub async fn can_admin_repo(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    actor_id: Option<i64>,
) -> Result<bool> {
    let Some(actor_id) = actor_id else {
        return Ok(false);
    };
    if owns_personally(repo, actor_id) {
        return Ok(true);
    }
    if rg_db::ops::repo_collaborator_ops::get_permission(db, repo.id, actor_id)
        .await?
        .as_deref()
        == Some("admin")
    {
        return Ok(true);
    }
    let Some(org_id) = repo.org_id else {
        return Ok(false);
    };
    let Some(member) = rg_db::ops::org_ops::find_org_member(db, org_id, actor_id).await? else {
        return Ok(false);
    };
    if matches!(member.role.as_str(), "owner" | "admin") {
        return Ok(true);
    }
    rg_db::ops::org_ops::is_member_of_admin_team(db, org_id, actor_id).await
}

/// What `user_id` may do in `repo` without a collaborator row of their own, in
/// the words of one: `admin`, `write`, `read`, or nothing.
///
/// The rules are those of [`can_read_repo`], [`can_write_repo`] and
/// [`can_admin_repo`], less the grant, and have to stay the same: this is what
/// a person keeps when the grant is taken away. That a public repository is
/// everybody's to read is not a right of theirs and is not counted.
pub async fn held_without_a_grant<C: sea_orm::ConnectionTrait>(
    db: &C,
    repo: &rg_db::entities::repository::Model,
    user_id: i64,
) -> Result<Option<&'static str>> {
    if owns_personally(repo, user_id) {
        return Ok(Some("admin"));
    }
    match repo.org_id {
        Some(org_id) => {
            rg_db::ops::org_ops::level_through_org(db, org_id, user_id, Default::default()).await
        }
        None => Ok(None),
    }
}

/// Whether `actor_id` may dispose of `repo` itself — delete it, or transfer it
/// to another namespace. Stronger than [`can_admin_repo`].
///
/// A personal repository is its `owner_id`'s and nobody else's. An
/// organization repository is the organization's, and the people who may
/// dispose of it are the members holding the `owner` role — not `owner_id`
/// (see [`owns_personally`]), and deliberately not the `admin` role: an admin
/// runs the organization day to day without being entitled to destroy or give
/// away what it holds, the line `RepoAdmin` / `RepoOwner` already draws for a
/// collaborator with `admin` permission.
///
/// Not cached: delete and transfer are the rarest operations a repository sees.
pub async fn can_own_repo(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    actor_id: Option<i64>,
) -> Result<bool> {
    let Some(actor_id) = actor_id else {
        return Ok(false);
    };
    let Some(org_id) = repo.org_id else {
        return Ok(repo.owner_id == actor_id);
    };
    Ok(rg_db::ops::org_ops::find_org_member(db, org_id, actor_id)
        .await?
        .is_some_and(|member| member.role == "owner"))
}

/// Create a new repository (bare git init + DB record).
/// If org_id is Some, the repo belongs to the organization.
///
/// Legacy signature — kept for internal callers that don't need template options.
pub async fn create_repo(
    db: &DatabaseConnection,
    owner_id: i64,
    name: &str,
    description: Option<&str>,
    is_private: bool,
    repo_root: &std::path::Path,
    org_id: Option<i64>,
) -> Result<rg_db::entities::repository::Model> {
    create_repo_with_opts(
        db,
        CreateRepoOptions {
            by: None,
            owner_id,
            name: name.to_string(),
            description: description.map(str::to_string),
            is_private,
            org_id,
            default_branch: Some("main".to_string()),
            auto_init: false,
            gitignores: None,
            license: None,
            readme: None,
            issue_labels: None,
            owner_display_name: String::new(),
            git_author_name: None,
            git_author_email: None,
        },
        repo_root,
    )
    .await
}

/// Create a new repository with full template/auto-init support.
pub async fn create_repo_with_opts(
    db: &DatabaseConnection,
    opts: CreateRepoOptions,
    repo_root: &std::path::Path,
) -> Result<rg_db::entities::repository::Model> {
    crate::storage_work::recorded(create_repo_with_post_commit(db, opts, repo_root, || {
        std::future::ready(())
    }))
    .await
}

/// Own a repository directory until the async caller has received the finished
/// blocking phase. Dropping a `spawn_blocking` join future does not stop its
/// closure; if initialization then succeeds, the otherwise-unobserved return
/// value removes the directory instead of leaving an unreferenced name behind.
struct UncommittedRepositoryStorage {
    path: std::path::PathBuf,
    made: DirectoryId,
    consequence: String,
    armed: bool,
    /// Nobody may take the path before the directory is gone from it.
    _work: Option<StorageWork>,
}

impl UncommittedRepositoryStorage {
    fn new(
        path: std::path::PathBuf,
        made: DirectoryId,
        consequence: String,
        work: Option<StorageWork>,
    ) -> Self {
        Self {
            path,
            made,
            consequence,
            armed: true,
            _work: work,
        }
    }

    /// Leave the directory where it is, and answer which one it was.
    fn disarm(&mut self) -> DirectoryId {
        self.armed = false;
        self.made.clone()
    }

    fn discard(mut self) -> bool {
        let discarded = discard_unreferenced_repo_dir(&self.path, &self.made, &self.consequence);
        self.armed = false;
        discarded
    }
}

impl Drop for UncommittedRepositoryStorage {
    fn drop(&mut self) {
        if self.armed {
            discard_unreferenced_repo_dir(&self.path, &self.made, &self.consequence);
        }
    }
}

/// card_552648b36416: the door, apart from the database's key behind it. With
/// the key alone a twin still costs a created directory (or a moved one) before
/// the insert is refused; the door refuses it before anything is touched.
#[cfg(test)]
mod repo_name_case_tests {
    use super::ensure_repo_name_free;
    use sea_orm::Set;

    #[tokio::test]
    async fn a_name_is_taken_in_any_case_but_never_by_the_repository_claiming_it() {
        let db = crate::test_support::migrated_memory_database().await;
        let owner = rg_db::ops::user_ops::create_user(&db, "door", "door@example.invalid", "", "")
            .await
            .expect("seed the owner");
        let now = chrono::Utc::now();
        let held = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                owner_id: Set(owner.id),
                name: Set("Payments".to_string()),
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
        .expect("seed the repository");

        for spelling in ["Payments", "payments", "PAYMENTS"] {
            let refused = ensure_repo_name_free(&db, owner.id, None, spelling, None, "taken")
                .await
                .expect_err(spelling);
            assert!(
                refused.downcast_ref::<crate::error::Conflict>().is_some(),
                "{spelling}: {refused:#}"
            );
        }
        ensure_repo_name_free(&db, owner.id, None, "payments", Some(held.id), "taken")
            .await
            .expect("a repository may take another case of its own name");
        ensure_repo_name_free(&db, owner.id, None, "payments-v2", None, "taken")
            .await
            .expect("a free name");
        ensure_repo_name_free(
            &db,
            owner.id,
            Some(held.id + 100),
            "payments",
            None,
            "taken",
        )
        .await
        .expect("another namespace holds no spelling of it");
    }
}

#[cfg(test)]
mod uncommitted_repository_storage_tests {
    use super::{DirectoryId, UncommittedRepositoryStorage};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    /// A cancelled fork waiter does not cancel `spawn_blocking`. The directory
    /// guard therefore has to stay inside the blocking work until its result is
    /// received; otherwise a successful clone can outlive the request without
    /// a repository row pointing at it.
    #[tokio::test]
    async fn cancelling_a_fork_clone_keeps_storage_cleanup_attached_to_blocking_work() {
        let directory = tempfile::tempdir().expect("tempdir");
        let target = directory.path().join("fork-owner/repository.git");

        let release = Arc::new(Barrier::new(2));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let operation_release = Arc::clone(&release);
        let target_for_clone = target.clone();
        let operation = tokio::spawn(async move {
            crate::blocking::run_blocking_git("test repository fork", move || {
                std::fs::create_dir_all(&target_for_clone).expect("fork clone fixture");
                let made = DirectoryId::of(&target_for_clone).expect("fork clone fixture");
                let pending = UncommittedRepositoryStorage::new(
                    target_for_clone,
                    made,
                    "the cancelled fork would reserve its repository name forever".to_string(),
                    None,
                );
                entered_tx
                    .send(())
                    .expect("test still awaits the fork clone start");
                operation_release.wait();
                Ok(pending)
            })
            .await
        });

        entered_rx.await.expect("fork clone starts");
        operation.abort();
        let join_error = match operation.await {
            Ok(_) => panic!("the fork waiter completed after it was aborted"),
            Err(error) => error,
        };
        assert!(
            join_error.is_cancelled(),
            "the request must be cancelled while blocking work owns the fork directory"
        );
        release.wait();

        for _ in 0..100 {
            if !target.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("cancelled fork leaked storage at {}", target.display());
    }

    #[test]
    fn only_the_directory_that_was_made_is_discarded() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        let pending = || {
            let made = rg_process::directory_name::create(&at("app.git")).unwrap();
            UncommittedRepositoryStorage::new(at("app.git"), made, String::new(), None)
        };
        assert!(pending().discard());
        assert!(!at("app.git").exists());
        drop(pending());
        assert!(!at("app.git").exists());

        for (gone, by_drop) in [("first", false), ("second", true)] {
            let pending = pending();
            std::fs::rename(at("app.git"), at(gone)).unwrap();
            std::fs::create_dir(at("app.git")).unwrap();
            std::fs::write(at("app.git").join("whose"), "theirs").unwrap();
            if by_drop {
                drop(pending);
            } else {
                assert!(pending.discard());
            }
            assert!(at("app.git").join("whose").exists(), "by_drop: {by_drop}");
            std::fs::remove_dir_all(at("app.git")).unwrap();
        }
    }
}

/// Create the source row, then expose the historical post-commit FTS window to
/// a deterministic regression test. Production has no index write in that
/// window: source-table triggers are the sole owner of `repos_fts`.
async fn create_repo_with_post_commit<F, Fut>(
    db: &DatabaseConnection,
    opts: CreateRepoOptions,
    repo_root: &std::path::Path,
    after_source_commit: F,
) -> Result<rg_db::entities::repository::Model>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let default_branch = opts.default_branch.as_deref().unwrap_or("main");
    let owner_id = opts.owner_id;
    let name = &opts.name;

    // Validate repo name (prevents path traversal via repo name). Both this and
    // the name conflict below are the caller's to fix and carry
    // `InvalidRequest`; the git init, the `create_dir_all` and every query in
    // this function are ours and must not be reported as a bad request.
    crate::validate_repo_name(name).map_err(|error| {
        crate::error::invalid_request(format!("invalid repository name: {name} ({error})"))
    })?;

    // The default branch is caller input too, and it reaches `git init -b` and
    // `set_bare_repo_head_to_branch` unaltered. Checked here, before the first
    // `create_dir`, so a spelling Git can never accept costs no directory, no
    // gix init and no row — and is answered as the client error it is instead
    // of as an operational 500 raised after the storage already existed.
    rg_git::refname::validate_branch_name(default_branch)
        .map_err(|_| crate::error::invalid_request("invalid default branch name"))?;

    // Check name conflict — in the namespace being created in, which is the
    // organization when `opts.org_id` names one and the owner's account
    // otherwise. Not `owner_id` alone: that is the same account for a user and
    // for every organization they own.
    ensure_repo_name_free(
        db,
        owner_id,
        opts.org_id,
        name,
        None,
        &format!("repository '{name}' already exists"),
    )
    .await?;

    // Determine path prefix: org name or user name.
    let path_prefix = repository_namespace_name(db, owner_id, opts.org_id).await?;

    // Create bare git repo on disk using gix
    let git_path = repo_root.join(format!("{}/{}.git", path_prefix, name));
    let namespace_dir = git_path
        .parent()
        .context("repository path has no namespace directory")?
        .to_path_buf();
    // Create the parent first, then claim the final path with one non-recursive
    // create. `create_dir_all(git_path)` accepted an occupied directory and
    // left gix to turn the ordinary state conflict into an anonymous 500.
    crate::blocking::change_repository("creating a repository namespace", move || {
        std::fs::create_dir_all(&namespace_dir).map_err(|error| {
            crate::platform::fs::path_error(
                "repository namespace directory",
                &namespace_dir,
                &error,
                crate::platform::fs::REPO_ROOT_HINT,
            )
        })
    })
    .await?;
    let creation_id = uuid::Uuid::new_v4().simple().to_string();
    let creation_journal = crate::deletion_recovery::journal_at(repo_root);
    crate::deletion_recovery::open_repository_creation(
        &creation_journal,
        &creation_id,
        "repository creation",
        &git_path,
        owner_id,
        opts.org_id,
        name,
    )
    .await?;
    let git_path_for_init = git_path.clone();
    let opts_for_init = opts.clone();
    let default_branch_for_init = default_branch.to_string();
    let path_prefix_for_init = path_prefix.clone();
    let work = crate::storage_work::current();
    let initialized = crate::blocking::change_repository(
        "initializing repository storage",
        move || {
            let made = match directory_name::create(&git_path_for_init) {
                Ok(made) => made,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Ok(Err((
                        crate::error::conflict(format!(
                            "repository storage for '{path_prefix_for_init}/{}' is already occupied",
                            opts_for_init.name
                        )),
                        true,
                    )));
                }
                Err(error) => {
                    return Ok(Err((
                        crate::platform::fs::path_error(
                            "repository directory",
                            &git_path_for_init,
                            &error,
                            crate::platform::fs::REPO_ROOT_HINT,
                        ),
                        true,
                    )));
                }
            };

            let pending = UncommittedRepositoryStorage::new(
                git_path_for_init.clone(),
                made,
                recreate_blocked_by(&opts_for_init.name),
                work,
            );
            let init_result = (|| -> Result<()> {
                gix::create::into(
                    &git_path_for_init,
                    gix::create::Kind::Bare,
                    gix::create::Options::default(),
                )
                .with_context(|| format!("gix init --bare failed for {git_path_for_init:?}"))?;

                let bare_repo = rg_git::repository::open(&git_path_for_init).with_context(|| {
                    format!(
                        "failed to open newly-created bare repository {git_path_for_init:?}"
                    )
                })?;

                // `gix::create` inherits its HEAD from the gix template (currently
                // `refs/heads/main`), which is independent of the branch the caller asked
                // us to create. Set it before every later success path, including an empty
                // repository, so the database and Git agree about the default branch.
                set_bare_repo_head_to_branch(&bare_repo, &default_branch_for_init)?;

                if opts_for_init.auto_init {
                    auto_init_repo(
                        &git_path_for_init,
                        &opts_for_init.name,
                        opts_for_init.description.as_deref().unwrap_or(""),
                        &default_branch_for_init,
                        opts_for_init.gitignores.as_deref(),
                        opts_for_init.license.as_deref(),
                        opts_for_init.readme.as_deref(),
                        &opts_for_init.owner_display_name,
                        opts_for_init
                            .git_author_name
                            .as_deref()
                            .filter(|name| !name.trim().is_empty())
                            .unwrap_or_else(|| {
                                if opts_for_init.owner_display_name.trim().is_empty() {
                                    "Plombir Git"
                                } else {
                                    opts_for_init.owner_display_name.as_str()
                                }
                            }),
                        opts_for_init
                            .git_author_email
                            .as_deref()
                            .filter(|email| !email.trim().is_empty())
                            .unwrap_or("plombir-git@example.invalid"),
                    )
                    .context("auto-initialization failed")?;
                }
                Ok(())
            })();

            match init_result {
                Ok(()) => Ok(Ok(pending)),
                Err(error) => {
                    let discarded = pending.discard();
                    Ok(Err((error, discarded)))
                }
            }
        },
    )
    .await?;
    let mut initialized = match initialized {
        Ok(initialized) => initialized,
        Err((error, storage_released)) => {
            if storage_released {
                crate::deletion_recovery::close(&creation_journal, &creation_id).await;
            }
            return Err(error);
        }
    };
    // From this statement onwards the existing creation journal, DB rollback
    // and post-commit namespace recheck own the directory. Disarm before the
    // first DB await so its cancellation semantics stay exactly as before.
    let made = initialized.disarm();

    // Insert DB record
    let now = Utc::now();
    let model = RepoActiveModel {
        owner_id: Set(owner_id),
        name: Set(name.to_string()),
        description: Set(opts.description),
        is_private: Set(opts.is_private),
        default_branch: Set(default_branch.to_string()),
        stars_count: Set(0),
        forks_count: Set(0),
        org_id: Set(opts.org_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    };

    // Same rollback as the auto-init branch above, for the same reason: the
    // bare repository is on disk and this row is what was supposed to point at
    // it. Leaving it makes the name permanently un-creatable.
    //
    // Losing the namespace-unique race is the same outcome `ensure_repo_name_free`
    // reports, reached a moment later: someone else claimed the name first. It
    // is answered in that check's words rather than as a server fault. Only
    // that one loss is folded; every other write failure stays an error, and
    // the directory is discarded either way.
    //
    // Except for a COMMIT nobody confirmed: the row may be there and name it
    // (card_8e7d85f9d48c).
    let created = repo_ops::create_with_lfs_objects(db, opts.by, model, Vec::new()).await;
    let repo = match created {
        Ok(repo) => repo,
        Err(error) if deletion_recovery::left_for_recovery(&error, "repository", &creation_id) => {
            return Err(error);
        }
        Err(error) => {
            if discard_unreferenced_repo_dir_blocking(&git_path, &made, &recreate_blocked_by(name))
                .await
            {
                crate::deletion_recovery::close(&creation_journal, &creation_id).await;
            }
            return Err(if rg_db::is_unique_violation_anyhow(&error) {
                crate::error::conflict(format!("repository '{name}' already exists"))
            } else {
                error
            });
        }
    };

    if let Err(error) =
        crate::deletion_recovery::mark_committed(&creation_journal, &creation_id).await
    {
        tracing::warn!(
            repo_id = repo.id,
            path = %git_path.display(),
            error = %format!("{error:#}"),
            "repository creation committed, but its recovery entry could not be marked committed"
        );
    }

    // The namespace was resolved several statements ago, and nothing since then
    // has been holding it: a `DELETE /orgs/{name}` or a
    // `DELETE /admin/users/{id}` could have claimed it for retirement,
    // inventoried its repositories and found none — all while this request was
    // initialising Git — and the row above would then be a live repository
    // whose owner is on its way out, with bytes no collector ever walks
    // (card_b6dd1fb60659, card_da1abc6074ac).
    //
    // Re-reading the claim *after* the row is committed is what closes that: if
    // the claim landed before this read, this request lost and undoes itself
    // here; if it lands after, the deleter's own re-inventory necessarily sees
    // this committed row and retires it. One of the two always happens, and the
    // argument rests on nothing stronger than "a committed write is visible to
    // a read that starts later", which every supported backend gives.
    if let Err(error) = namespace_still_accepts_repository(
        db,
        repo.owner_id,
        opts.org_id,
        &path_prefix,
        name,
        "not created",
    )
    .await
    {
        // Undo in the order that leaves nothing dangling: the row first, so the
        // directory it named is unreferenced before it is discarded.
        if let Err(rollback_error) = repo_ops::delete_by_id(db, repo.id).await {
            tracing::error!(
                repo_id = repo.id,
                owner_id,
                org_id = opts.org_id,
                reason = %format!("{error:#}"),
                error = %format!("{rollback_error:#}"),
                "repository was created into a namespace that is being deleted, and removing the \
                 row failed — it now names an owner that is gone"
            );
            return Err(rollback_error);
        }
        if discard_unreferenced_repo_dir_blocking(&git_path, &made, &recreate_blocked_by(name))
            .await
        {
            crate::deletion_recovery::close(&creation_journal, &creation_id).await;
        }
        return Err(error);
    }

    crate::deletion_recovery::close(&creation_journal, &creation_id).await;

    after_source_commit().await;

    // Create default issue labels if requested
    if let Some(ref label_set) = opts.issue_labels {
        if label_set != "none" {
            if let Err(e) = create_default_labels(db, repo.id, label_set).await {
                tracing::warn!(repo_id = repo.id, label_set = %label_set, error = %format!("{e:#}"),
                    "failed to create default labels");
            }
        }
    }

    // Count the creation here (not in the HTTP handler) so the REST path and the
    // import subsystem (`resolve_or_create_target_repo`) both funnel through one
    // recording site.
    crate::metrics_hook::record_repo_created();

    Ok(repo)
}

/// Set the symbolic HEAD of a bare repository to one of its branches.
///
/// Written on create from the branch the request asked for, and again by
/// [`crate::push_hooks`] when a first push lands on a *different* branch than
/// the one HEAD was pointed at — see `adopt_unborn_head` there for why an
/// unborn HEAD next to a full history is not a state a repository may stay in.
///
/// The branch can be unborn; the symbolic reference still records the branch a
/// first push and a clone must use. This is intentionally fallible: persisting a
/// row after the Git repository rejected the requested reference would make a
/// successful create response lie about the repository's state.
pub(crate) fn set_bare_repo_head_to_branch(repo: &gix::Repository, branch: &str) -> Result<()> {
    use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
    use gix::refs::{FullName, Target};

    let branch_ref: FullName = format!("refs/heads/{branch}")
        .try_into()
        .map_err(|error| anyhow::anyhow!("invalid default branch reference: {error}"))?;
    let head_name: FullName = "HEAD"
        .try_into()
        .map_err(|error| anyhow::anyhow!("invalid HEAD reference: {error}"))?;

    repo.edit_reference(RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: "set default branch".into(),
            },
            expected: PreviousValue::Any,
            new: Target::Symbolic(branch_ref),
        },
        name: head_name,
        deref: false,
    })
    .map_err(|error| anyhow::anyhow!("failed to set HEAD to refs/heads/{branch}: {error}"))?;

    Ok(())
}

/// Roll back a repository directory that a failed step left with no row
/// pointing at it.
///
/// Deliberately not [`discard_dir`]: its message is about a temporary working
/// tree and the remedy it names is `TMPDIR`, while these paths are the
/// canonical location every create checks before it does anything. A leftover
/// here is not disk noise — it is a repository name that can no longer be
/// created. The caller still has to report the failure that triggered the
/// rollback, so a failed rollback can only be logged, and `consequence` is what
/// makes that line worth reading.
///
/// Only the directory that was `made` for the repository goes. Another one at `path`
/// is somebody else's: it stays, and there is nothing left to roll back.
fn discard_unreferenced_repo_dir(
    path: &std::path::Path,
    made: &DirectoryId,
    consequence: &str,
) -> bool {
    match DirectoryId::of(path) {
        Ok(there) if there == *made => {}
        Ok(_) => {
            tracing::warn!(
                path = %path.display(),
                "another directory has taken the path of a repository that was not created; it \
                 was left in place"
            );
            return true;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to look at a repository directory that no row points at, so it was left \
                 in place: {consequence}"
            );
            return false;
        }
    }
    match std::fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to roll back a repository directory that no row points at: {consequence}"
            );
            false
        }
    }
}

/// Take away the directories a retired namespace kept its repositories in: its
/// own, and `<name>.lfs` of the older LFS layout.
///
/// Only when empty. What else lies there was put there by somebody, and is not
/// the server's to delete. Nothing depends on either, so a failure is logged.
///
/// Called while the namespace is still claimed: a moment later the name may be
/// somebody else's, with a repository being created in it.
pub(crate) async fn remove_empty_namespace(repo_root: &std::path::Path, name: &str) {
    for directory in [name.to_string(), format!("{name}.lfs")] {
        let path = repo_root.join(directory);
        match tokio::fs::remove_dir(&path).await {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                ) => {}
            Err(error) => tracing::warn!(
                path = %path.display(),
                error = %error,
                "could not remove the empty directory of a deleted namespace"
            ),
        }
    }
}

async fn discard_unreferenced_repo_dir_blocking(
    path: &std::path::Path,
    made: &DirectoryId,
    consequence: &str,
) -> bool {
    let path = path.to_path_buf();
    let made = made.clone();
    let consequence = consequence.to_string();
    let path_for_log = path.clone();
    match crate::blocking::change_repository("rolling back repository storage", move || {
        Ok(discard_unreferenced_repo_dir(&path, &made, &consequence))
    })
    .await
    {
        Ok(discarded) => discarded,
        Err(error) => {
            tracing::warn!(
                path = %path_for_log.display(),
                error = %format!("{error:#}"),
                "failed to join repository storage rollback; its recovery entry remains open"
            );
            false
        }
    }
}

/// What an operator sees next when the rollback above fails.
fn recreate_blocked_by(name: &str) -> String {
    format!(
        "creating {name} will keep failing with \"repository already exists\" until the directory \
         is removed by hand"
    )
}

/// Convert a local path to a git-compatible URL format.
/// On Windows, converts "D:\path\to\repo" to "file:///D:/path/to/repo".
/// On Unix, converts "/path/to/repo" to "file:///path/to/repo".
fn path_to_git_url(path: &std::path::Path) -> Result<String> {
    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("failed to canonicalize path: {:?}", path))?;

    let path_str = canonical.to_string_lossy().to_string();

    // On Windows, convert "D:\path" to "file:///D:/path"
    // On Unix, convert "/path" to "file:///path"
    if cfg!(windows) {
        // Windows path like "D:\path\to\repo"
        // Step 1: Replace backslashes with forward slashes
        let with_forward_slash = path_str.replace('\\', "/");
        // Step 2: Ensure drive letter is followed by colon and slash
        // "D:/path/to/repo" -> "file:///D:/path/to/repo"
        Ok(format!("file:///{}", with_forward_slash))
    } else {
        // Unix path like "/path/to/repo"
        // "file:///path/to/repo"
        Ok(format!("file://{}", path_str))
    }
}

/// Absolute filesystem path for an entry that does **not exist yet** — the
/// destination of a `git clone`, say, which the clone itself creates.
///
/// [`std::fs::canonicalize`] requires every component of the path to exist, so
/// the final one cannot be resolved *before* the operation that creates it;
/// asking anyway is how forking answered 500 to everyone. Resolve the parent
/// instead — the caller has just created it — and re-append the name: symlinks
/// above the entry are still collapsed and the result is absolute regardless of
/// the process working directory.
fn path_for_new_entry(path: &std::path::Path) -> Result<std::path::PathBuf> {
    let parent = path
        .parent()
        .with_context(|| format!("path has no parent directory: {:?}", path))?;
    let name = path
        .file_name()
        .with_context(|| format!("path has no final component: {:?}", path))?;
    let canonical_parent = std::fs::canonicalize(parent)
        .with_context(|| format!("failed to canonicalize parent directory: {:?}", parent))?;
    Ok(canonical_parent.join(name))
}

/// Auto-initialize a bare repo with initial files (README, LICENSE, .gitignore)
/// by creating a temp working tree, committing, and pushing to the bare repo.
// Wide by design: threads the full initial-commit context (paths, names, author identity).
#[allow(clippy::too_many_arguments)]
fn auto_init_repo(
    bare_path: &std::path::Path,
    repo_name: &str,
    description: &str,
    default_branch: &str,
    gitignores_key: Option<&str>,
    license_key: Option<&str>,
    readme_key: Option<&str>,
    owner_name: &str,
    git_author_name: &str,
    git_author_email: &str,
) -> Result<()> {
    // Canonicalize the bare repo path so git push works from any working directory
    let canonical_bare = std::fs::canonicalize(bare_path)
        .with_context(|| format!("bare repo path does not exist: {:?}", bare_path))?;

    // Staged from the path the caller derived from `repo_root`, not from the
    // canonical one: the startup sweep walks `repo_root` as configured, so a
    // tree placed on the far side of a symlinked storage root would sit outside
    // the only pass that will ever look for it again.
    let tmp = stage_worktree_beside(
        "auto-init working tree",
        bare_path,
        crate::staging::WorktreePurpose::Init,
    )?;
    let bare_path = canonical_bare;

    // One cleanup point behind the body, the shape `update_files_in_commit`
    // already uses. `tmp` is a whole working tree, and a `?` or `bail!` that
    // slipped past a per-branch `discard_dir` left it behind for good — under a
    // UUID name nothing in the logs can tie back to a repository.
    let result = (|| -> Result<()> {
        // Init a non-bare repo in the temp dir
        let gateway = rg_git::cli_gateway::GitCommandGateway::new()
            .with_context(|| "git CLI not available")?;
        let output = gateway
            .run(&["init", "-b", default_branch], Some(&tmp))
            .with_context(|| format!("git init failed in {:?}", tmp))?;
        output
            .ensure_success()
            .with_context(|| format!("git init failed in {:?}", tmp))?;

        // Write README.md if specified
        let mut files_written = false;

        // Write .gitignore if specified
        if let Some(key) = gitignores_key {
            if !key.is_empty() {
                if let Some(tmpl) = templates::gitignore_content(key) {
                    std::fs::write(tmp.join(".gitignore"), tmpl.content)
                        .context("failed to write .gitignore")?;
                    files_written = true;
                }
            }
        }

        // Write LICENSE if specified (with year/author substitution)
        if let Some(key) = license_key {
            if !key.is_empty() {
                if let Some(tmpl) = templates::license_content(key) {
                    let year = Utc::now().format("%Y").to_string();
                    let content = tmpl
                        .content
                        .replace("{YEAR}", &year)
                        .replace("{AUTHOR}", owner_name);
                    std::fs::write(tmp.join("LICENSE"), content)
                        .context("failed to write LICENSE")?;
                    files_written = true;
                }
            }
        }

        // Write README.md if specified (default to "default" if auto_init but no template specified)
        let readme_key = readme_key.unwrap_or("default");
        if !readme_key.is_empty() {
            if let Some(content) = templates::readme_content(readme_key, repo_name, description) {
                std::fs::write(tmp.join("README.md"), content)
                    .context("failed to write README.md")?;
                files_written = true;
            }
        }

        // If no files were written, skip the commit — the tail still cleans up.
        if !files_written {
            tracing::info!(%repo_name, "auto_init: no template files to commit, skipping");
            return Ok(());
        }

        // git add all files
        let output = gateway
            .run(&["add", "-A"], Some(&tmp))
            .context("git add failed")?;
        output.ensure_success().context("git add failed")?;

        // git commit (identity env via gateway)
        let identity = git_identity_env(git_author_name, git_author_email);
        let output = gateway
            .run_with_env(&["commit", "-m", "Initial commit"], Some(&tmp), &identity)
            .context("git commit failed")?;
        if !output.success() {
            bail!("git commit failed: {}", output.stderr_str());
        }

        // git push to the bare repo
        let push_url =
            path_to_git_url(&bare_path).context("failed to convert bare repo path to git URL")?;
        let refspec = format!("{}:{}", default_branch, default_branch);

        let output = gateway
            .run_with_env(
                &[
                    "push",
                    "--quiet",
                    &rg_git::invocation::receive_pack_option(),
                    &push_url,
                    &refspec,
                ],
                Some(&tmp),
                &[rg_git::kept_refs::SKIP_GONE_REFS],
            )
            .context("git push failed")?;
        if !output.success() {
            bail!("git push to bare repo failed: {}", output.stderr_str());
        }

        tracing::info!(
            repo = %repo_name,
            branch = %default_branch,
            "auto-initialized repository with template files"
        );

        Ok(())
    })();
    discard_dir("auto-init working tree", &tmp);
    result
}

/// Build git identity env vars for commit commands run via `GitCommandGateway`.
///
/// Returns a borrowed array suitable for `gateway.run_with_env(...)`. Used
/// instead of setting env on a raw `Command` now that commits go through the
/// gateway rather than spawning git directly.
fn git_identity_env<'a>(name: &'a str, email: &'a str) -> [(&'a str, &'a str); 4] {
    [
        ("GIT_AUTHOR_NAME", name),
        ("GIT_AUTHOR_EMAIL", email),
        ("GIT_COMMITTER_NAME", name),
        ("GIT_COMMITTER_EMAIL", email),
    ]
}

/// Create default issue labels for a newly created repository.
async fn create_default_labels(
    db: &DatabaseConnection,
    repo_id: i64,
    label_set: &str,
) -> Result<()> {
    let labels = templates::default_labels(label_set);

    for label_def in &labels {
        let now = Utc::now();
        let model = rg_db::entities::label::ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo_id),
            name: Set(label_def.name.clone()),
            color: Set(label_def.color.clone()),
            description: Set(Some(label_def.description.clone())),
            created_at: Set(now),
            updated_at: Set(now),
        };
        rg_db::ops::label_ops::create(db, model).await?;
    }

    tracing::info!(
        repo_id = repo_id,
        count = labels.len(),
        "created default issue labels"
    );

    Ok(())
}

/// Star a repository. Returns true if newly starred, false if unstarred.
pub async fn toggle_star(db: &DatabaseConnection, user_id: i64, repo_id: i64) -> Result<bool> {
    let starred = rg_db::ops::repo_star_ops::toggle_star(db, user_id, repo_id).await?;
    // Refresh cache count field
    rg_db::ops::repo_ops::update_stars_count(db, repo_id).await?;
    Ok(starred)
}

/// Check if user has starred a repo.
pub async fn is_starred(db: &DatabaseConnection, user_id: i64, repo_id: i64) -> Result<bool> {
    rg_db::ops::repo_star_ops::is_starred(db, user_id, repo_id).await
}

/// List stargazers of a repo.
pub async fn list_stargazers(
    db: &DatabaseConnection,
    repo_id: i64,
    offset: u64,
    limit: u64,
) -> Result<(Vec<rg_db::ops::repo_star_ops::Stargazer>, i64)> {
    rg_db::ops::repo_star_ops::list_stargazers(db, repo_id, offset, limit).await
}

/// The three values `repo_watch.watch_state` is allowed to hold.
///
/// The column is a bare `String`, and the subscribe endpoint used to write the
/// request body into it unchecked: `{"state": "wathcing"}` answered `200 OK`
/// with `{"watch_state": "wathcing"}`, the row was written, and the user was
/// never notified about anything again — a typo silently unsubscribed them,
/// with the API reporting success. The delivery side reads the state through an
/// allowlist (see [`crate::notification`]), so anything outside these three is
/// not "some other subscription", it is a permanently dead row.
///
/// Kept as a parsed type rather than a `matches!` at the handler so both doors
/// — `PUT /watch` and any future caller of [`set_watch`] — go through the same
/// check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchState {
    /// Send me notifications for this repository.
    Watching,
    /// Subscribed to nothing — what `DELETE /watch` writes.
    NotWatching,
    /// Explicitly muted.
    Ignoring,
}

impl WatchState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Watching => "watching",
            Self::NotWatching => "not_watching",
            Self::Ignoring => "ignoring",
        }
    }

    /// Parse a client-supplied state, rejecting anything else as a 400.
    ///
    /// The message is a fixed description of the rule (H-05) and deliberately
    /// does not echo the offending value back to the client.
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "watching" => Ok(Self::Watching),
            "not_watching" => Ok(Self::NotWatching),
            "ignoring" => Ok(Self::Ignoring),
            _ => Err(crate::error::invalid_request(
                "invalid watch state: expected one of watching, not_watching, ignoring",
            )),
        }
    }
}

/// Set watch state for a repo. Returns new watch_state.
///
/// Validates `state` against [`WatchState`] — an unrecognised state is a
/// rejected request, never a stored row.
pub async fn set_watch(
    db: &DatabaseConnection,
    user_id: i64,
    repo_id: i64,
    state: &str,
) -> Result<String> {
    let state = WatchState::parse(state)?;
    if let Some(state) =
        rg_db::ops::repo_watch_ops::set_watch_state(db, user_id, repo_id, state.as_str()).await?
    {
        return Ok(state);
    }

    if rg_db::ops::repo_ops::find_by_id(db, repo_id)
        .await?
        .is_none()
    {
        return Err(crate::error::not_found("repository"));
    }
    if rg_db::ops::user_ops::find_by_id(db, user_id)
        .await?
        .is_none()
    {
        return Err(crate::error::not_found("user"));
    }

    anyhow::bail!("db: watch row disappeared while user {user_id} and repository {repo_id} remain")
}

/// Get watch state.
pub async fn get_watch(
    db: &DatabaseConnection,
    user_id: i64,
    repo_id: i64,
) -> Result<Option<String>> {
    rg_db::ops::repo_watch_ops::get_watch_state(db, user_id, repo_id).await
}

#[derive(Debug)]
struct StagedBlobPrefix {
    live: BlobKey,
    staged: BlobKey,
}

/// The repository-shaped blob prefixes owned by a repository, one per feature.
///
/// The OCI registry is deliberately not among them even though its keys are
/// repository-shaped (`oci/<owner>/<repo>/...`): it holds a backend handle of
/// its own, so staging its prefix through *this* storage would be a
/// compensation aimed at the wrong store. It is retired by
/// [`OciStorage::stage_repository_deletion`](crate::package_registry::oci::storage::OciStorage::stage_repository_deletion),
/// which also reaches the two things no `BlobKey` names — the chunked-upload
/// tree and the legacy on-disk layout.
///
/// The `packages` prefix likewise covers only the file rows whose
/// `storage_path` is a key: rows inherited from before the blob-storage
/// migration hold an absolute path and are retired by
/// [`legacy_package_file_paths`] instead.
fn repository_blob_prefixes(
    namespace: &str,
    repo: &rg_db::entities::repository::Model,
    deletion_id: &str,
) -> Result<Vec<StagedBlobPrefix>> {
    let repo_id = repo.id.to_string();
    let live = [
        (
            "packages",
            BlobKey::from_segments(["packages", namespace, repo.name.as_str()])?,
        ),
        (
            "lfs",
            BlobKey::from_segments(["lfs", namespace, repo.name.as_str()])?,
        ),
        (
            "releases",
            BlobKey::from_segments(["releases", namespace, repo.name.as_str()])?,
        ),
        (
            "attachments",
            BlobKey::from_segments(["attachments", repo_id.as_str()])?,
        ),
    ];

    live.into_iter()
        .map(|(kind, live)| {
            let staged = BlobKey::from_segments([
                "_deleted",
                "repositories",
                repo_id.as_str(),
                deletion_id,
                kind,
            ])?;
            Ok(StagedBlobPrefix { live, staged })
        })
        .collect()
}

/// The CI artifact prefixes owned by a repository, one per job.
///
/// Artifacts are keyed `artifacts/jobs/<job_id>/<object>`, so unlike packages,
/// LFS, releases and attachments they have no repository-shaped prefix: the
/// only way from a repository to its artifact bytes is through the job ids its
/// pipelines own. `job_ids` therefore comes from the database, never from a
/// string prefix over the storage keys — a repository named `demo` must not
/// decide the fate of objects it merely shares a spelling with.
///
/// Job ids are unique instance-wide and never reissued, so a job that uploaded
/// nothing simply has no directory: [`BlobStorage::move_prefix`] answers
/// `Ok(false)` for it and the prefix never enters the staged set.
fn artifact_blob_prefixes(
    job_ids: &[i64],
    repo_id: i64,
    deletion_id: &str,
) -> Result<Vec<StagedBlobPrefix>> {
    let repo_id = repo_id.to_string();
    job_ids
        .iter()
        .map(|job_id| {
            let job_id = job_id.to_string();
            Ok(StagedBlobPrefix {
                live: BlobKey::from_segments(["artifacts", "jobs", job_id.as_str()])?,
                staged: BlobKey::from_segments([
                    "_deleted",
                    "repositories",
                    repo_id.as_str(),
                    deletion_id,
                    "artifacts",
                    "jobs",
                    job_id.as_str(),
                ])?,
            })
        })
        .collect()
}

/// One repository-shaped blob namespace moved between two live owners.
struct TransferredBlobPrefix {
    source: BlobKey,
    destination: BlobKey,
}

/// The blob namespaces whose location changes when a repository is transferred.
///
/// Attachments are deliberately absent: they are keyed by immutable repository
/// id, not by the owner/repository spelling. OCI has its own transfer primitive
/// because it may be configured on a dedicated backend and also owns upload and
/// legacy-directory trees that are not `BlobKey`s.
fn repository_transfer_blob_prefixes(
    source_namespace: &str,
    destination_namespace: &str,
    repo_name: &str,
    destination_repo_name: &str,
) -> Result<Vec<TransferredBlobPrefix>> {
    ["packages", "lfs", "releases"]
        .into_iter()
        .map(|kind| {
            Ok(TransferredBlobPrefix {
                source: BlobKey::from_segments([kind, source_namespace, repo_name])?,
                destination: BlobKey::from_segments([
                    kind,
                    destination_namespace,
                    destination_repo_name,
                ])?,
            })
        })
        .collect()
}

async fn restore_transferred_blob_prefixes(
    storage: &dyn BlobStorage,
    prefixes: &[TransferredBlobPrefix],
    repo_id: i64,
) -> bool {
    let mut restored = true;
    for prefix in prefixes.iter().rev() {
        match storage
            .move_prefix(&prefix.destination, &prefix.source)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                restored = false;
                tracing::warn!(
                                repo_id,
                                moved_to = %prefix.destination,
                                belongs_at = %prefix.source,
                                "failed to restore a repository blob prefix after transfer aborted — the active repository can no longer reach these blobs until the prefix is moved back by hand"
                );
            }
            Err(error) => {
                restored = false;
                tracing::warn!(
                                repo_id,
                                moved_to = %prefix.destination,
                                belongs_at = %prefix.source,
                                %error,
                                "failed to restore a repository blob prefix after transfer aborted — the active repository can no longer reach these blobs until the prefix is moved back by hand"
                );
            }
        }
    }
    restored
}

async fn transfer_blob_prefixes(
    storage: &dyn BlobStorage,
    prefixes: Vec<TransferredBlobPrefix>,
    repo_id: i64,
) -> Result<Vec<TransferredBlobPrefix>> {
    let mut moved = Vec::new();
    for prefix in prefixes {
        match storage
            .move_prefix(&prefix.source, &prefix.destination)
            .await
        {
            Ok(true) => moved.push(prefix),
            Ok(false) => {}
            Err(error) => {
                let restored = restore_transferred_blob_prefixes(storage, &moved, repo_id).await;
                let error = deletion_recovery::unless_restored(restored, error.into());
                return Err(error).with_context(|| {
                    format!(
                        "failed to move repository blob prefix {} to {}",
                        prefix.source, prefix.destination
                    )
                });
            }
        }
    }
    Ok(moved)
}

/// An optional, historical on-disk namespace moved between two live owners.
struct TransferredRepositoryDirectory {
    source: std::path::PathBuf,
    destination: std::path::PathBuf,
    kind: &'static str,
}

fn transfer_optional_repository_directory(
    source: std::path::PathBuf,
    destination: std::path::PathBuf,
    kind: &'static str,
) -> Result<Option<TransferredRepositoryDirectory>> {
    match source.try_exists() {
        Ok(false) => return Ok(None),
        Ok(true) => {}
        Err(error) => {
            return Err(crate::platform::fs::path_error(
                kind,
                &source,
                &error,
                crate::platform::fs::BLOB_STORAGE_HINT,
            ));
        }
    }
    match destination.try_exists() {
        Ok(false) => {}
        Ok(true) => {
            return Err(crate::platform::fs::path_error(
                kind,
                &destination,
                &std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination directory already exists",
                ),
                crate::platform::fs::BLOB_STORAGE_HINT,
            ));
        }
        Err(error) => {
            return Err(crate::platform::fs::path_error(
                kind,
                &destination,
                &error,
                crate::platform::fs::BLOB_STORAGE_HINT,
            ));
        }
    }
    let parent = destination
        .parent()
        .context("repository transfer destination has no parent directory")?;
    std::fs::create_dir_all(parent).map_err(|error| {
        crate::platform::fs::path_error(
            kind,
            parent,
            &error,
            crate::platform::fs::BLOB_STORAGE_HINT,
        )
    })?;
    std::fs::rename(&source, &destination).map_err(|error| {
        crate::platform::fs::path_error(
            kind,
            &source,
            &error,
            crate::platform::fs::BLOB_STORAGE_HINT,
        )
    })?;
    Ok(Some(TransferredRepositoryDirectory {
        source,
        destination,
        kind,
    }))
}

fn restore_transferred_repository_directories(
    directories: &[TransferredRepositoryDirectory],
    repo_id: i64,
) -> bool {
    let mut restored = true;
    for directory in directories.iter().rev() {
        if let Err(error) = std::fs::rename(&directory.destination, &directory.source) {
            restored = false;
            tracing::warn!(
                repo_id,
                storage = directory.kind,
                moved_to = %directory.destination.display(),
                belongs_at = %directory.source.display(),
                %error,
                "failed to restore a historical repository storage directory after transfer aborted — the active repository can no longer reach these bytes until the directory is moved back by hand"
            );
        }
    }
    restored
}

fn restore_transferred_repository_directory(
    moved_path: &std::path::Path,
    source_path: &std::path::Path,
    repo_id: i64,
) -> bool {
    if let Err(error) = std::fs::rename(moved_path, source_path) {
        tracing::warn!(
            repo_id,
            moved_to = %moved_path.display(),
            belongs_at = %source_path.display(),
            %error,
            "failed to restore a repository directory after transfer aborted — the active repository is unreachable until the directory is moved back by hand"
        );
        return false;
    }
    true
}

async fn restore_blob_prefixes(
    storage: &dyn BlobStorage,
    prefixes: &[StagedBlobPrefix],
    repo_id: i64,
) -> bool {
    let mut restored = true;
    for prefix in prefixes.iter().rev() {
        match storage.move_prefix(&prefix.staged, &prefix.live).await {
            Ok(true) => {}
            Ok(false) => {
                restored = false;
                tracing::warn!(
                                repo_id,
                                staged_prefix = %prefix.staged,
                                live_prefix = %prefix.live,
                                "failed to restore a repository blob prefix after deletion aborted — the staged prefix disappeared and the active repository may now reference missing blobs"
                );
            }
            Err(error) => {
                restored = false;
                tracing::warn!(
                                repo_id,
                                staged_prefix = %prefix.staged,
                                live_prefix = %prefix.live,
                                %error,
                                "failed to restore a repository blob prefix after deletion aborted — the active repository can no longer reach these blobs until the prefix is moved back by hand"
                );
            }
        }
    }
    restored
}

async fn stage_blob_prefixes(
    storage: &dyn BlobStorage,
    prefixes: Vec<StagedBlobPrefix>,
    repo_id: i64,
) -> Result<Vec<StagedBlobPrefix>> {
    let mut staged = Vec::new();
    for prefix in prefixes {
        match storage.move_prefix(&prefix.live, &prefix.staged).await {
            Ok(true) => staged.push(prefix),
            Ok(false) => {}
            Err(error) => {
                let restored = restore_blob_prefixes(storage, &staged, repo_id).await;
                let error = deletion_recovery::unless_restored(restored, error.into());
                return Err(error).with_context(|| {
                    format!(
                        "failed to stage repository blob prefix {} at {}",
                        prefix.live, prefix.staged
                    )
                });
            }
        }
    }
    Ok(staged)
}

fn restore_repository_directory(
    staged_path: &std::path::Path,
    repo_path: &std::path::Path,
    repo_id: i64,
) -> bool {
    if let Err(rollback_error) = std::fs::rename(staged_path, repo_path) {
        tracing::warn!(
            repo_id,
            staged_at = %staged_path.display(),
            belongs_at = %repo_path.display(),
            error = %rollback_error,
            "failed to restore a repository directory after deletion aborted — the active row is now unreachable until the directory is moved back by hand"
        );
        return false;
    }
    true
}

/// A repository-owned directory that does not belong to a [`BlobStorage`]
/// backend and therefore has to participate in deletion through ordinary
/// filesystem renames.
///
/// Visible to the rest of the crate because the repository is not the only
/// thing whose deletion owns such a directory: `DELETE /mirror` retires
/// `<repo_root>/<repo_id>.mirror` on its own, and a second copy of the
/// stage/restore/retire dance is a copy that can drift away from this one.
pub(crate) struct RepositoryFilesystemDirectory {
    pub(crate) live: std::path::PathBuf,
    pub(crate) kind: &'static str,
    pub(crate) hint: &'static str,
}

/// One filesystem directory moved out of its live namespace before the
/// repository row is soft-deleted.
pub(crate) struct StagedRepositoryFilesystemDirectory {
    pub(crate) live: std::path::PathBuf,
    pub(crate) staged: std::path::PathBuf,
    pub(crate) kind: &'static str,
    pub(crate) hint: &'static str,
}

/// The absolute paths of this repository's pre-migration package files.
///
/// `package_files.storage_path` holds a [`BlobKey`] for everything Plombir Git
/// itself writes, but rows inherited from before the blob-storage migration
/// hold an absolute filesystem path instead. Those bytes sit outside
/// `packages/<owner>/<repo>`, so the prefix move cannot reach them — and every
/// other door treats them as live storage: `PackageStorage::read_file`,
/// `file_path` and `delete_file` all carry a legacy branch, and a single
/// version delete already stages them by path. Left out of the repository
/// deletion they outlive the rows that named them, in the live namespace, with
/// no tombstone and no sweep that would ever find them again.
///
/// Ownership is read from the database rather than inferred from the shape of
/// the key, for the same reason CI artifacts are: a failed inventory has to be
/// a failed deletion, not a deletion that quietly keeps the files.
async fn legacy_package_file_paths(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Vec<std::path::PathBuf>> {
    let storage_paths = rg_db::ops::package_file_ops::list_storage_paths_by_repo(db, repo_id)
        .await
        .with_context(|| {
            format!(
                "failed to inventory the package files of repository {repo_id} — its \
                 pre-migration package storage cannot be retired without them"
            )
        })?;
    let mut paths = std::collections::BTreeSet::new();
    for storage_path in storage_paths {
        if BlobKey::new(storage_path.as_str()).is_ok() {
            continue;
        }
        let path = std::path::PathBuf::from(&storage_path);
        // A path with no final component names no file, so there is nothing to
        // rename beside itself. Skipping it keeps a nonsense row from making
        // the repository undeletable, but it is a row an operator has to see.
        if path.file_name().is_none() {
            tracing::warn!(
                repo_id,
                storage_path,
                "package file row holds neither a blob key nor a path with a final component; \
                 repository deletion cannot stage it"
            );
            continue;
        }
        paths.insert(path);
    }
    Ok(paths.into_iter().collect())
}

fn repository_filesystem_directories(
    repo_root: &std::path::Path,
    namespace: &str,
    repo: &rg_db::entities::repository::Model,
    job_ids: &[i64],
    legacy_package_files: &[std::path::PathBuf],
) -> Vec<RepositoryFilesystemDirectory> {
    let mut directories = vec![
        RepositoryFilesystemDirectory {
            live: crate::lfs::service::lfs_root(repo_root, namespace, &repo.name),
            kind: "legacy LFS directory",
            hint: crate::platform::fs::LFS_STORAGE_HINT,
        },
        // Pre-migration release assets are still a live read path — the blob
        // store reporting the key missing is what sends `resolve_asset_source` to
        // this directory — and a transfer already moves it with the repository.
        // Left out of the deletion it outlives the row that owned it, with no
        // sweep anywhere that walks the filesystem to find it again.
        RepositoryFilesystemDirectory {
            live: crate::release::service::legacy_asset_root(repo_root, namespace, &repo.name),
            kind: "legacy release asset directory",
            hint: crate::platform::fs::REPO_ROOT_HINT,
        },
        RepositoryFilesystemDirectory {
            live: crate::ci_cache::archive_dir(repo_root, repo.id),
            kind: "CI cache directory",
            hint: crate::platform::fs::CI_CACHE_DIR_HINT,
        },
        // A mirrored repository keeps a full clone of its upstream beside the
        // Git tree. It is the largest thing a repository owns after the tree
        // itself, and it was left out of this list entirely: the deletion
        // answered `2xx` having retired everything else and left a complete
        // copy of a third-party remote on disk, under a name (`<repo_id>`) no
        // later namespace can ever collide with and no sweep anywhere walks
        // (card_374998ffebc1).
        RepositoryFilesystemDirectory {
            live: crate::mirror::service::mirror_clone_path(repo_root, repo.id),
            kind: "mirror clone directory",
            hint: crate::platform::fs::REPO_ROOT_HINT,
        },
    ];
    directories.extend(job_ids.iter().map(|job_id| RepositoryFilesystemDirectory {
        live: crate::artifact::staging_directory(repo_root, *job_id),
        kind: "legacy CI artifact directory",
        hint: crate::platform::fs::BLOB_STORAGE_HINT,
    }));
    directories.extend(
        legacy_package_files
            .iter()
            .map(|path| RepositoryFilesystemDirectory {
                live: path.clone(),
                kind: "legacy package file",
                hint: crate::platform::fs::BLOB_STORAGE_HINT,
            }),
    );
    directories
}

pub(crate) fn restore_repository_filesystem_directories(
    directories: &[StagedRepositoryFilesystemDirectory],
    repo_id: i64,
) -> bool {
    let mut restored = true;
    for directory in directories.iter().rev() {
        if let Err(error) = std::fs::rename(&directory.staged, &directory.live) {
            restored = false;
            tracing::warn!(
                repo_id,
                storage = directory.kind,
                staged_at = %directory.staged.display(),
                belongs_at = %directory.live.display(),
                %error,
                "failed to restore a repository filesystem directory after deletion aborted — the active repository can no longer reach these bytes until the directory is moved back by hand"
            );
        }
    }
    restored
}

/// Name where each directory will go, without moving any of them.
///
/// Split from the staging below so a deletion can declare its whole tombstone
/// to [`crate::deletion_recovery`] *before* the first rename. Growing the
/// journal entry as the renames succeed would leave exactly the gap the journal
/// exists to close: the stop this protects against is the one that runs no
/// further code at all.
pub(crate) fn plan_repository_filesystem_directories(
    directories: Vec<RepositoryFilesystemDirectory>,
    repo_id: i64,
    deletion_id: &str,
) -> Result<Vec<StagedRepositoryFilesystemDirectory>> {
    directories
        .into_iter()
        .map(|directory| {
            let file_name = directory
                .live
                .file_name()
                .context("repository filesystem path has no final component")?;
            let staged = directory.live.with_file_name(format!(
                "{}.deleted-{repo_id}-{deletion_id}",
                file_name.to_string_lossy()
            ));
            Ok(StagedRepositoryFilesystemDirectory {
                live: directory.live,
                staged,
                kind: directory.kind,
                hint: directory.hint,
            })
        })
        .collect()
}

/// Every representation a planned set of directories will move, for the journal.
pub(crate) fn planned_filesystem_journal(
    planned: &[StagedRepositoryFilesystemDirectory],
) -> Result<Vec<crate::deletion_recovery::StagedBytes>> {
    planned
        .iter()
        .map(|directory| {
            crate::deletion_recovery::StagedBytes::path(&directory.live, &directory.staged)
        })
        .collect()
}

pub(crate) fn stage_repository_filesystem_directories(
    directories: Vec<StagedRepositoryFilesystemDirectory>,
    repo_id: i64,
) -> Result<Vec<StagedRepositoryFilesystemDirectory>> {
    let mut staged_directories = Vec::new();
    for directory in directories {
        let staged = directory.staged.clone();
        match std::fs::symlink_metadata(&directory.live) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                let restored =
                    restore_repository_filesystem_directories(&staged_directories, repo_id);
                return Err(deletion_recovery::unless_restored(
                    restored,
                    crate::platform::fs::path_error(
                        directory.kind,
                        &directory.live,
                        &error,
                        directory.hint,
                    ),
                ))
                .with_context(|| {
                    format!(
                        "failed to inspect repository filesystem storage at {}",
                        directory.live.display()
                    )
                });
            }
        }

        match std::fs::symlink_metadata(&staged) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) => {
                let restored =
                    restore_repository_filesystem_directories(&staged_directories, repo_id);
                return Err(deletion_recovery::unless_restored(
                    restored,
                    crate::platform::fs::path_error(
                        directory.kind,
                        &staged,
                        &std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            "repository deletion staging path already exists",
                        ),
                        directory.hint,
                    ),
                ));
            }
            Err(error) => {
                let restored =
                    restore_repository_filesystem_directories(&staged_directories, repo_id);
                return Err(deletion_recovery::unless_restored(
                    restored,
                    crate::platform::fs::path_error(
                        directory.kind,
                        &staged,
                        &error,
                        directory.hint,
                    ),
                ))
                .with_context(|| {
                    format!(
                        "failed to inspect repository deletion staging path {}",
                        staged.display()
                    )
                });
            }
        }

        if let Err(error) = std::fs::rename(&directory.live, &staged) {
            let restored = restore_repository_filesystem_directories(&staged_directories, repo_id);
            return Err(deletion_recovery::unless_restored(
                restored,
                crate::platform::fs::path_error(
                    directory.kind,
                    &directory.live,
                    &error,
                    directory.hint,
                ),
            ))
            .with_context(|| {
                format!(
                    "failed to stage repository filesystem storage at {}",
                    staged.display()
                )
            });
        }
        staged_directories.push(directory);
    }
    Ok(staged_directories)
}

pub(crate) fn retire_repository_filesystem_directories(
    directories: Vec<StagedRepositoryFilesystemDirectory>,
    repo_id: i64,
) -> Result<()> {
    let mut cleanup_error = None;
    for directory in directories {
        let removal = match std::fs::symlink_metadata(&directory.staged) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                std::fs::remove_dir_all(&directory.staged)
            }
            Ok(_) => std::fs::remove_file(&directory.staged),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => Err(error),
        };
        match removal {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    repo_id,
                    storage = directory.kind,
                    staged_at = %directory.staged.display(),
                    live_path = %directory.live.display(),
                    %error,
                    "repository is deleted and the live filesystem path is free, but its staged data remains and must be removed by hand"
                );
                if cleanup_error.is_none() {
                    cleanup_error = Some(
                        crate::platform::fs::path_error(
                            directory.kind,
                            &directory.staged,
                            &error,
                            directory.hint,
                        )
                        .context(format!(
                            "failed to retire repository filesystem storage staged at {} from live path {}",
                            directory.staged.display(),
                            directory.live.display()
                        )),
                    );
                }
            }
        }
    }
    cleanup_error.map_or(Ok(()), Err)
}

/// The refusal of whoever wants to move or delete a repository that is being
/// imported into, if it is.
///
/// It names the imports and whose they are. Everybody who may move or delete a
/// repository administers it, or the server, and so may stop them too.
async fn import_in_the_way(
    db: &DatabaseConnection,
    repo_id: i64,
    namespace: &str,
    name: &str,
) -> Result<Option<anyhow::Error>> {
    let imports = rg_db::ops::import_task_ops::active_for_target(db, repo_id, namespace, name)
        .await
        .context("failed to check for imports in flight into a repository")?;
    if imports.is_empty() {
        return Ok(None);
    }
    let mut named = Vec::new();
    for import in &imports {
        let importer = rg_db::ops::user_ops::find_by_id(db, import.user_id).await?;
        named.push(match importer {
            Some(importer) => format!("import {} of '{}'", import.id, importer.username),
            None => format!("import {}", import.id),
        });
    }
    Ok(Some(crate::error::conflict(format!(
        "repository '{namespace}/{name}' is being imported into ({}); cancel that with `DELETE \
         /api/v1/imports/{{id}}`, or wait for it to finish, before the repository is moved or \
         deleted",
        named.join(", ")
    ))))
}

/// `error`, with the imports it is about if it says that `repo` is taken and
/// they are who has it.
async fn naming_the_import(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    error: anyhow::Error,
) -> anyhow::Error {
    if !operation_lock::is_busy(&error) {
        return error;
    }
    let import = async {
        let namespace = repository_namespace_name(db, repo.owner_id, repo.org_id).await?;
        import_in_the_way(db, repo.id, &namespace, &repo.name).await
    };
    match import.await {
        Ok(Some(refusal)) => operation_lock::refused_as(error, || refusal),
        Ok(None) => error,
        Err(unread) => {
            tracing::warn!(
                repo_id = repo.id,
                error = %format!("{unread:#}"),
                "could not tell whether an import has a repository somebody wants to move or delete"
            );
            error
        }
    }
}

async fn ensure_repository_deletion_is_quiescent(
    db: &DatabaseConnection,
    repo_id: i64,
    namespace: &str,
    name: &str,
) -> Result<()> {
    let active = rg_db::ops::pipeline_ops::count_active_pipelines(db, repo_id)
        .await
        .context("failed to check active CI pipelines before repository deletion")?;
    if active > 0 {
        return Err(crate::error::conflict(format!(
            "repository has {active} active CI pipeline(s); cancel them or wait for them to finish before deleting the repository"
        )));
    }

    // A transfer in flight has already moved some of this repository's storage
    // out of the namespace below, and the paths this deletion is about to probe
    // will therefore be empty. Without this the missing directory reads as "the
    // end state you asked for is already true", the row gets soft-deleted, and a
    // transfer that then refuses returns the bytes to a namespace nothing names
    // any more (card_507ff03ec043).
    //
    // Refusing is retryable by construction: the caller is `delete_repo`, whose
    // every path restores what it staged, and the account/organization deletions
    // above it reopen their own claim and report an error the request can repeat
    // once the transfer has finished.
    if let Some(lease) = rg_db::ops::repo_ops::transfer_lease_in_flight(
        db,
        repo_id,
        Utc::now() - rg_db::ops::repo_ops::TRANSFER_LEASE_STALE_AFTER,
    )
    .await
    .context("failed to check for a repository transfer in flight before deletion")?
    {
        return Err(crate::error::conflict(format!(
            "repository is being transferred from '{}' to '{}'; wait for that transfer to finish \
             before deleting it",
            lease.source_namespace, lease.destination_namespace
        )));
    }

    // An import is the third writer this function cannot see from the row: a
    // detached `tokio::spawn` that resolved its target once and reaches
    // `git clone` later, deciding what to do from the presence of a `HEAD`
    // file alone. Deleting underneath it retires `<namespace>/<name>.git`, the
    // clone reads that missing directory as "nothing here yet", and the whole
    // upstream lands back under the *canonical* name the deletion just freed —
    // bytes nothing owns, which the next repository created with that name then
    // inherits (card_a3ce6a2363a7). The mirror clone this echoes was at least
    // named after a `repo_id` that could never collide.
    //
    // Retryable on the same terms as the two checks above: the import ends by
    // itself, and `delete_repo` restores everything it staged before returning.
    if let Some(refusal) = import_in_the_way(db, repo_id, namespace, name).await? {
        return Err(refusal);
    }

    // And the fourth: a mirror pass, which owns `<repo_root>/<repo_id>.mirror`
    // for as long as its `git` subprocess runs. `sync_mirror` re-reads this
    // repository's lifecycle immediately before it spawns `git`, which is what
    // keeps a pass from *starting* under a completed deletion — but a pass that
    // already started keeps writing to the absolute path it was handed, so a
    // deletion beginning now would retire that directory and hand back a `200`
    // while a full copy of somebody's upstream reappeared at the same path
    // (card_a1f2a20281af).
    //
    // Refusing here is the cheap half: it costs no staging. The half that is
    // load-bearing is `soft_delete_unless_mirror_syncing`, which repeats this
    // read inside the transaction that soft-deletes the row — a gate and the
    // write it guards are two statements, and the lease can be taken between
    // them. Retryable on the same terms as the checks above: a pass ends by
    // itself and `delete_repo` restores everything it staged.
    if rg_db::ops::mirror_ops::sync_lease_in_flight(
        db,
        repo_id,
        Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
    )
    .await
    .context("failed to check for a mirror sync in flight before repository deletion")?
    .is_some()
    {
        return Err(mirror_sync_in_flight());
    }
    Ok(())
}

/// The refusal both mirror-sync checks give, so a caller cannot tell which of
/// the two noticed — the early one that costs no staging, or the one inside the
/// soft-delete transaction.
fn mirror_sync_in_flight() -> anyhow::Error {
    crate::error::conflict(
        "this repository's mirror is syncing right now; wait for that pass to finish before \
         deleting the repository",
    )
}

/// Delete a repository's Git/blob data and soft-delete its metadata row.
///
/// The filesystems and database cannot share a transaction. Rename every live
/// namespace out of the way first, then mutate the row. If any prepare step or
/// the database step fails, move the prepared namespaces back. Once the row is
/// deleted, the tombstones are unreachable and can be physically removed
/// without keeping the repository name occupied.
///
/// CI artifacts join that set through their jobs rather than through a
/// repository-shaped prefix (see [`artifact_blob_prefixes`]). The inventory
/// query runs before anything is moved, so a database that cannot answer
/// "which jobs are yours" aborts the deletion instead of reporting a success
/// that leaves artifact bytes live with no owner and no collector. The
/// artifact *rows* stay where every other child table stays — behind the
/// repository's own soft-delete — and the retention sweep that later reaches
/// one finds its object already gone, which
/// [`BlobStorage::delete`] reports as
/// `Ok(false)`, not as a failure.
///
/// Pre-migration package files join it the same way and for the same reason
/// (see [`legacy_package_file_paths`]): their rows hold an absolute path, not a
/// key, so the `packages/<owner>/<repo>` prefix move passes them by.
///
/// The OCI registry joins the set through its own storage rather than through
/// `blob_storage`, because it may be configured onto a different backend and
/// because two of the three things it owns — the chunked-upload tree and the
/// legacy on-disk layout — are directories no `BlobKey` names. It obeys the
/// same rule: staged before the row is touched, restored if the row will not
/// move, discarded only afterwards.
///
/// All of it runs under the repository's [`operation_lock`] and that of its
/// mirror's clone. A repository that somebody else is moving or deleting is
/// refused as a conflict, and so is one whose mirror is being synced.
///
/// The audit log hears nothing of it, which suits a test and nobody else. The
/// server deletes through [`delete_repo_with_audit`], also when the repository
/// goes with its account or organization.
pub async fn delete_repo(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    repo: &rg_db::entities::repository::Model,
) -> Result<()> {
    delete_under_locks(db, repo_root, blob_storage, oci_storage, repo, None).await
}

/// [`delete_repo`], with `audit` as the line about it in the audit log.
///
/// The line is written in the transaction that retires the row. So it is there
/// exactly when the repository is gone, whatever becomes of this process or of
/// the cleanup afterwards: an error can also mean that only the cleanup failed
/// (card_cb354009d3a6). `by` is who asked for it, if it takes a right on the repository:
/// that transaction asks for the right once more.
pub async fn delete_repo_with_audit(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    repo: &rg_db::entities::repository::Model,
    audit: &AuditEvent,
    by: Option<Asker>,
) -> Result<()> {
    let audit = Some((audit, by));
    delete_under_locks(db, repo_root, blob_storage, oci_storage, repo, audit).await
}

async fn delete_under_locks(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    repo: &rg_db::entities::repository::Model,
    audit: Option<(&AuditEvent, Option<Asker>)>,
) -> Result<()> {
    let lock = match operation_lock::take(repo_root, Subject::Repository(repo.id)).await {
        Ok(lock) => lock,
        Err(error) => return Err(naming_the_import(db, repo, error).await),
    };
    lock.scope(async {
        // The lease `ensure_repository_deletion_is_quiescent` asks for is given
        // away once its server is dead. A git of that server can still be at work.
        let clone =
            crate::mirror::service::take_clone(repo_root, repo.id, mirror_sync_in_flight).await?;
        clone
            .scope(delete_locked_repository(
                db,
                repo_root,
                blob_storage,
                oci_storage,
                repo,
                audit,
            ))
            .await
    })
    .await
}

async fn delete_locked_repository(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    asked_for: &rg_db::entities::repository::Model,
    audit: Option<(&AuditEvent, Option<Asker>)>,
) -> Result<()> {
    // What an earlier operation left aside is brought home first, so that it is
    // deleted along.
    deletion_recovery::settle_before(repo_root, blob_storage, db, asked_for.id).await?;

    // The caller read the row before the lock was taken, and a move may have
    // finished in between.
    let current = repo_ops::find_by_id(db, asked_for.id)
        .await?
        .ok_or_else(|| crate::error::not_found("repository"))?;
    let same_namespace = match (current.org_id, asked_for.org_id) {
        (None, None) => current.owner_id == asked_for.owner_id,
        (current, asked_for) => current == asked_for,
    };
    if !same_namespace {
        return Err(crate::error::conflict(
            "this repository has just been moved to another owner; it was not deleted",
        ));
    }
    let repo = &current;

    // `_ci_cache/<repo_id>` and `_artifacts/jobs/<job_id>` are writable by CI
    // workers outside this function, and `<namespace>/<name>.git` is writable
    // by an import worker. Refuse before the first rename rather than moving a
    // directory while a live job or import can immediately recreate it. The
    // namespace is resolved first because the import check is keyed on the
    // `owner/name` pair a task that has not resolved its target yet carries.
    let namespace = repository_namespace_name(db, repo.owner_id, repo.org_id).await?;
    ensure_repository_deletion_is_quiescent(db, repo.id, &namespace, &repo.name).await?;
    let (plan, journal_entry) =
        plan_repository_deletion(db, repo_root, oci_storage, repo, &namespace).await?;

    // Everything above only *named* things; nothing has moved yet, which is what
    // makes this the last moment a complete journal entry can be written. Every
    // rename below is reversible only by a process that survives to reverse it,
    // and this entry is what lets the next process do it instead.
    deletion_recovery::open_repository_deletion(
        blob_storage,
        &plan.deletion_id,
        repo.id,
        journal_entry,
    )
    .await?;

    let staged =
        stage_repository_deletion(blob_storage, oci_storage, repo, &namespace, plan).await?;

    // A trigger already past its repository lookup can race the first check.
    // Recheck after every storage namespace is staged; if it published work in
    // that window, restore everything and make the caller retry only after the
    // pipeline has settled.
    if let Err(error) =
        ensure_repository_deletion_is_quiescent(db, repo.id, &namespace, &repo.name).await
    {
        return Err(staged
            .unwind(blob_storage, oci_storage, repo.id, error)
            .await);
    }

    match retire_repository_row(db, repo.id, audit).await {
        RowDeletion::Deleted(_) => {}
        RowDeletion::Refused(error) => {
            return Err(staged
                .unwind(blob_storage, oci_storage, repo.id, error)
                .await);
        }
        RowDeletion::Undecided(error) => return Err(deletion_recovery::undecided(&error)),
    }

    invalidate_perm_cache_repo(db, repo.id);

    // Count the deletion here (not in the HTTP handler) so the REST path, the
    // organization retirement and the account retirement all funnel through one
    // recording site. It sits directly after the commit rather than at the end
    // of the function: everything below is post-commit cleanup, and a repository
    // whose staged bytes could not be swept is still a repository that left the
    // live set — the gauge already dropped it.
    crate::metrics_hook::record_repo_deleted();

    let cleanup_error =
        record_committed_repository_deletion(db, blob_storage, repo, &staged.deletion_id).await;
    staged
        .retire(blob_storage, oci_storage, repo.id, cleanup_error)
        .await
        .map_or(Ok(()), Err)
}

/// What a repository deletion will move, named before anything moves.
struct RepositoryDeletionPlan {
    deletion_id: String,
    repo_path: std::path::PathBuf,
    staged_path: std::path::PathBuf,
    prefixes: Vec<StagedBlobPrefix>,
    planned_directories: Vec<StagedRepositoryFilesystemDirectory>,
}

/// Name every namespace `repo` owns and the journal entry that lets a later
/// process undo or finish the deletion. Nothing is moved here.
async fn plan_repository_deletion(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    repo: &rg_db::entities::repository::Model,
    namespace: &str,
) -> Result<(RepositoryDeletionPlan, Vec<deletion_recovery::StagedBytes>)> {
    let repo_path = repo_root.join(format!("{namespace}/{}.git", repo.name));
    let deletion_id = uuid::Uuid::new_v4().simple().to_string();
    // Validate every backend-neutral namespace before moving any live data. A
    // malformed historical name must fail without leaving Git staged aside.
    let mut prefixes = repository_blob_prefixes(namespace, repo, &deletion_id)?;
    // Same rule for the artifact namespaces, which additionally need the
    // database to name them: a failed inventory is a failed deletion, not a
    // deletion that quietly keeps the artifacts.
    let job_ids = rg_db::ops::pipeline_ops::list_job_ids_by_repo(db, repo.id)
        .await
        .with_context(|| {
            format!(
                "failed to inventory the CI jobs of repository {} — its artifact storage cannot \
                 be retired without them",
                repo.id
            )
        })?;
    prefixes.extend(artifact_blob_prefixes(&job_ids, repo.id, &deletion_id)?);
    // Pre-migration package files are the third namespace the database has to
    // name: they are absolute paths, so no prefix over the storage keys reaches
    // them. Same rule again — inventory before the first rename.
    let legacy_package_files = legacy_package_file_paths(db, repo.id).await?;
    let filesystem_directories = repository_filesystem_directories(
        repo_root,
        namespace,
        repo,
        &job_ids,
        &legacy_package_files,
    );
    let staged_path = repo_path.with_file_name(format!(
        "{}.deleted-{}-{}",
        repo_path
            .file_name()
            .context("repository path has no final component")?
            .to_string_lossy(),
        repo.id,
        deletion_id
    ));

    let planned_directories =
        plan_repository_filesystem_directories(filesystem_directories, repo.id, &deletion_id)?;
    let mut journal_entry = vec![deletion_recovery::StagedBytes::path(
        &repo_path,
        &staged_path,
    )?];
    journal_entry.extend(
        prefixes.iter().map(|prefix| {
            deletion_recovery::StagedBytes::blob_prefix(&prefix.live, &prefix.staged)
        }),
    );
    journal_entry.extend(planned_filesystem_journal(&planned_directories)?);
    journal_entry.extend(oci_storage.planned_repository_deletion_journal(
        namespace,
        &repo.name,
        repo.id,
        &deletion_id,
    )?);
    Ok((
        RepositoryDeletionPlan {
            deletion_id,
            repo_path,
            staged_path,
            prefixes,
            planned_directories,
        },
        journal_entry,
    ))
}

/// The namespaces of a repository being deleted, moved aside so that the row
/// can still be kept: [`Self::unwind`] puts them back, [`Self::retire`]
/// destroys them once the row is gone.
struct StagedRepositoryDeletion {
    deletion_id: String,
    repo_path: std::path::PathBuf,
    staged_path: std::path::PathBuf,
    /// Whether there was a Git directory to move aside.
    git_staged: bool,
    blobs: Vec<StagedBlobPrefix>,
    directories: Vec<StagedRepositoryFilesystemDirectory>,
    oci: Option<crate::package_registry::oci::storage::StagedOciRepository>,
}

/// Move every namespace of `plan` aside, Git first. A step that fails puts back
/// what the steps before it moved and closes the journal entry.
async fn stage_repository_deletion(
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    repo: &rg_db::entities::repository::Model,
    namespace: &str,
    plan: RepositoryDeletionPlan,
) -> Result<StagedRepositoryDeletion> {
    let RepositoryDeletionPlan {
        deletion_id,
        repo_path,
        staged_path,
        prefixes,
        planned_directories,
    } = plan;
    let git_staged = match repo_path.try_exists() {
        Ok(true) => std::fs::rename(&repo_path, &staged_path)
            .map(|()| true)
            .map_err(|error| {
                crate::platform::fs::path_error(
                    "repository directory",
                    &repo_path,
                    &error,
                    crate::platform::fs::REPO_ROOT_HINT,
                )
                .context(format!(
                    "failed to stage repository deletion at {}",
                    staged_path.display()
                ))
            }),
        // The requested end state is already true on disk. Still soft-delete
        // the row so metadata and storage converge instead of making an
        // idempotent delete impossible to finish.
        Ok(false) => Ok(false),
        Err(error) => Err(crate::platform::fs::path_error(
            "repository directory",
            &repo_path,
            &error,
            crate::platform::fs::REPO_ROOT_HINT,
        )),
    };
    let git_staged = match git_staged {
        Ok(git_staged) => git_staged,
        Err(error) => {
            // Nothing has moved yet.
            deletion_recovery::close(blob_storage, &deletion_id).await;
            return Err(error);
        }
    };
    let mut staged = StagedRepositoryDeletion {
        deletion_id,
        repo_path,
        staged_path,
        git_staged,
        blobs: Vec::new(),
        directories: Vec::new(),
        oci: None,
    };

    match stage_blob_prefixes(blob_storage, prefixes, repo.id).await {
        Ok(blobs) => staged.blobs = blobs,
        Err(error) => {
            return Err(staged
                .unwind(blob_storage, oci_storage, repo.id, error)
                .await);
        }
    }
    match stage_repository_filesystem_directories(planned_directories, repo.id) {
        Ok(directories) => staged.directories = directories,
        Err(error) => {
            return Err(staged
                .unwind(blob_storage, oci_storage, repo.id, error)
                .await);
        }
    }
    match oci_storage
        .stage_repository_deletion(namespace, &repo.name, repo.id, &staged.deletion_id)
        .await
    {
        Ok(oci) => staged.oci = Some(oci),
        Err(error) => {
            return Err(staged
                .unwind(blob_storage, oci_storage, repo.id, error)
                .await);
        }
    }
    Ok(staged)
}

impl StagedRepositoryDeletion {
    /// Put every staged namespace back, newest first: the repository stays as it
    /// was, and `error` says why. The journal entry is closed once all of it is
    /// back; what is not, only that entry can still find.
    async fn unwind(
        self,
        blob_storage: &dyn BlobStorage,
        oci_storage: &crate::package_registry::oci::storage::OciStorage,
        repo_id: i64,
        error: anyhow::Error,
    ) -> anyhow::Error {
        let mut restored = true;
        if let Some(oci) = self.oci {
            restored &= oci_storage.restore_repository(oci).await;
        }
        restored &= restore_repository_filesystem_directories(&self.directories, repo_id);
        restored &= restore_blob_prefixes(blob_storage, &self.blobs, repo_id).await;
        if self.git_staged {
            restored &= restore_repository_directory(&self.staged_path, &self.repo_path, repo_id);
        }
        let error = deletion_recovery::unless_restored(restored, error);
        if !deletion_recovery::left_bytes_behind(&error) {
            deletion_recovery::close(blob_storage, &self.deletion_id).await;
        }
        error
    }

    /// Destroy the staged namespaces of a repository whose row is gone, keeping
    /// `cleanup_error` (the first failure wins) and closing the journal entry
    /// only when everything went.
    async fn retire(
        self,
        blob_storage: &dyn BlobStorage,
        oci_storage: &crate::package_registry::oci::storage::OciStorage,
        repo_id: i64,
        mut cleanup_error: Option<anyhow::Error>,
    ) -> Option<anyhow::Error> {
        if self.git_staged {
            if let Err(error) = remove_staged_repository_directory(&self.staged_path, repo_id) {
                cleanup_error.get_or_insert(error);
            }
        }

        if let Err(error) = retire_repository_filesystem_directories(self.directories, repo_id) {
            cleanup_error.get_or_insert(error);
        }

        for prefix in self.blobs {
            if let Err(error) = blob_storage.delete_prefix(&prefix.staged).await {
                tracing::warn!(
                    repo_id,
                    staged_prefix = %prefix.staged,
                    live_prefix = %prefix.live,
                    %error,
                    "repository is deleted and its live blob namespace is free, but its staged blobs remain and must be removed by hand"
                );
                cleanup_error.get_or_insert_with(|| {
                    anyhow::Error::new(error).context(format!(
                        "failed to retire staged repository blobs at {}",
                        prefix.staged
                    ))
                });
            }
        }

        if let Some(oci) = self.oci {
            if let Err(error) = oci_storage.discard_repository(oci).await {
                cleanup_error.get_or_insert_with(|| {
                    error.context("failed to retire deleted repository registry data")
                });
            }
        }

        // Closed only when the whole post-commit cleanup went through. The
        // marker is down, so an entry that survives a failed removal is what
        // lets the next startup pass destroy what is left instead of leaving
        // every staged namespace to an operator.
        if cleanup_error.is_none() {
            deletion_recovery::close(blob_storage, &self.deletion_id).await;
        }
        cleanup_error
    }
}

/// Remove a deleted repository's staged Git directory; one already gone is
/// not a failure.
fn remove_staged_repository_directory(staged_path: &std::path::Path, repo_id: i64) -> Result<()> {
    match std::fs::remove_dir_all(staged_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            tracing::warn!(
                repo_id,
                path = %staged_path.display(),
                error = %error,
                "repository is deleted and its canonical name is free, but its old Git data \
                 remains on disk and must be removed by hand"
            );
            Err(crate::platform::fs::path_error(
                "staged repository directory",
                staged_path,
                &error,
                crate::platform::fs::REPO_ROOT_HINT,
            )
            .context("failed to retire deleted repository Git data"))
        }
    }
}

/// Take the repository row out of the live set — the last step of a deletion
/// that can still be taken back.
///
/// A mirror pass is the one writer whose claim can be read and refused
/// *atomically* with the write — it holds a lease row — so that check rides
/// inside this transaction rather than in front of it. See
/// `soft_delete_unless_mirror_syncing` for why the update comes before the read
/// there and what each interleaving resolves to.
async fn retire_repository_row(
    db: &DatabaseConnection,
    repo_id: i64,
    audit: Option<(&AuditEvent, Option<Asker>)>,
) -> RowDeletion {
    let stale_before = Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER;
    let retired = match audit {
        Some((audit, by)) => {
            repo_ops::soft_delete_with_audit(db, repo_id, stale_before, &audit.entry(), by).await
        }
        None => repo_ops::soft_delete_unless_mirror_syncing(db, repo_id, stale_before).await,
    };
    let error = match retired {
        Ok(rg_db::ops::repo_ops::RepositoryRetirement::Deleted) => {
            return RowDeletion::Deleted(true)
        }
        Ok(rg_db::ops::repo_ops::RepositoryRetirement::MirrorSyncInFlight) => {
            return RowDeletion::Refused(mirror_sync_in_flight());
        }
        Err(error) => error,
    };
    match row_after_error(db, repo_id, &error).await {
        Some(repo) if repo.deleted_at.is_some() => RowDeletion::Deleted(true),
        Some(_) => RowDeletion::Refused(error),
        None => RowDeletion::Undecided(error),
    }
}

/// The row of `repo_id` after its last change was answered with `error`, or
/// nothing when that cannot be found out.
///
/// An error does not say that the change was not made. It can come from a
/// `COMMIT` that went through while the connection with its answer was lost, and
/// bytes taken back then would be taken from where the row says they are. The
/// caller holds the repository's lock, so the row is its own to have changed.
async fn row_after_error(
    db: &DatabaseConnection,
    repo_id: i64,
    error: &anyhow::Error,
) -> Option<rg_db::entities::repository::Model> {
    // Whichever way it went, what is remembered about it may be out of date.
    invalidate_perm_cache_repo(db, repo_id);
    match rg_db::read_decided::<rg_db::entities::repository::Entity>(db, repo_id).await {
        Ok(row) => row,
        Err(unanswered) => {
            tracing::warn!(
                repo_id,
                error = %format!("{error:#}"),
                unanswered = %format!("{unanswered:#}"),
                "the last change of a repository's row ended with an error, and the database does \
                 not say whether it was made; its storage stays as it is until recovery finds out"
            );
            None
        }
    }
}

/// The bookkeeping that follows a committed repository deletion: the journal
/// marker, the code search index and the source's fork counter. Each failure is
/// reported rather than allowed to stop the rest.
async fn record_committed_repository_deletion(
    db: &DatabaseConnection,
    blob_storage: &dyn BlobStorage,
    repo: &rg_db::entities::repository::Model,
    deletion_id: &str,
) -> Option<anyhow::Error> {
    let mut cleanup_error = None;

    // Everything below is post-commit cleanup, so the tombstone is now a
    // tombstone rather than a rollback point. The marker is what says so to a
    // startup pass that finds this deletion half-finished — without it that
    // pass would put a deleted repository's storage back under a name the row
    // no longer holds. See `StagedPackageVersion::retire` for why a failure
    // here is reported rather than allowed to stop the cleanup.
    if let Err(error) = deletion_recovery::mark_committed(blob_storage, deletion_id).await {
        tracing::warn!(
            repo_id = repo.id,
            error = %format!("{error:#}"),
            "repository is deleted, but the deletion could not be marked committed"
        );
        cleanup_error = Some(error);
    }

    // `code_fts` is a second copy of the repository's source tree and has no
    // foreign key on any backend (SQLite's FTS5 virtual table cannot have one).
    // Clear it only after the soft-delete commits: every path above can still
    // restore the repository, while the indexer's live-row lock now prevents a
    // refresh that arrives later from publishing the snapshot again.
    if let Err(error) = crate::search::code_indexer::CodeIndexer::new(db.clone())
        .delete_repository_index(repo.id)
        .await
    {
        tracing::warn!(
            repo_id = repo.id,
            error = %format!("{error:#}"),
            "repository is deleted, but its code search index still retains source contents and \
             must be cleared by hand"
        );
        cleanup_error = Some(error.context(format!(
            "repository {} is deleted, but its code search index could not be cleared",
            repo.id
        )));
    }

    // The row has left the live set, so the source's `forks_count` — declared to
    // be `COUNT(*)` over `origin_repo_id = source AND deleted_at IS NULL` — is
    // now one higher than the rows it claims to count, and nothing else ever
    // recomputes it. The refresh belongs *after* the soft-delete and not before:
    // every path above still restores the row, and a counter lowered for a
    // deletion that then failed would be wrong in the other direction.
    //
    // A refresh that fails is reported like the other post-commit failures
    // rather than swallowed: the repository really is deleted, but the source's
    // shopfront is stale and only a later fork or unfork would repair it, so the
    // caller has to hear about it.
    if let Some(origin_repo_id) = repo.origin_repo_id {
        if let Err(error) = rg_db::ops::repo_ops::update_forks_count(db, origin_repo_id).await {
            tracing::warn!(
                repo_id = repo.id,
                origin_repo_id,
                error = %format!("{error:#}"),
                "fork is deleted, but its source's cached forks_count still counts it and must be \
                 refreshed by hand"
            );
            cleanup_error.get_or_insert_with(|| {
                error.context(format!(
                    "repository {} is deleted, but the cached forks_count of its source repository {} \
                     could not be refreshed",
                    repo.id, origin_repo_id
                ))
            });
        }
    }
    cleanup_error
}

/// A repository that was just forked, and the namespace name it landed under.
///
/// The name is returned rather than re-derived by the caller because it is the
/// one that was actually used to build the directory on disk: an audit entry or
/// a response that spells the fork's path differently from where it lives is a
/// record of something that did not happen.
pub struct ForkedRepo {
    pub repo: rg_db::entities::repository::Model,
    /// The `owner` half of the fork's public `owner/name` path.
    pub owner_name: String,
}

/// Fork `source_repo` into a namespace the caller has already authorized. An
/// organization is asked about once more by the transaction that writes the row.
///
/// **The read gate on the source is the caller's**, which is why the source
/// arrives as an already-resolved model rather than as a name to look up: the
/// HTTP route declares `RepoAuthRead` and the extractor hands the model over
/// having already asked `api::repo_access` whether this caller may read it.
/// This function used to re-decide that itself, off `can_read_repo` — a second
/// copy of the rule, living one crate away from the gate it was supposed to
/// mirror (card_b38bfb0f2b40).
#[allow(clippy::too_many_arguments)]
pub async fn fork_repo(
    db: &DatabaseConnection,
    user_id: i64,
    destination_org_id: Option<i64>,
    destination_namespace: Option<&str>,
    source_owner: &str,
    source_repo: &rg_db::entities::repository::Model,
    blob_storage: &dyn BlobStorage,
    repo_root: &std::path::Path,
    limits: &crate::storage_quota::StorageLimits,
) -> Result<ForkedRepo> {
    // Name already taken → 400. Each outcome carries its own type so the clone,
    // the `create_dir_all` and the queries in between keep their 5xx instead of
    // both answering 400.
    let repo_name = source_repo.name.as_str();

    // The forker id comes from a verified token, so a missing row here is our
    // inconsistency, not the caller's — it stays an untyped 500.
    let forker = user_ops::find_by_id(db, user_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("user not found"))?;

    // `NamespaceCreate` resolved the optional organization name and handed its
    // id to the HTTP handler. Keep the name too: it is the storage/audit path,
    // while `org_id` is the database namespace. An explicit personal owner is
    // accepted only when it is the authenticated forker's canonical username.
    let destination_namespace = match (destination_org_id, destination_namespace) {
        (Some(_), Some(namespace)) => namespace.to_string(),
        (Some(_), None) => {
            return Err(anyhow::anyhow!(
                "fork destination organization has no namespace name"
            ));
        }
        (None, Some(namespace)) if namespace == forker.username => forker.username.clone(),
        (None, Some(_)) => {
            return Err(anyhow::anyhow!(
                "fork destination namespace does not match the authenticated account"
            ));
        }
        (None, None) => forker.username.clone(),
    };

    let conflict_message = if destination_org_id.is_some() {
        format!("repository '{repo_name}' already exists in organization '{destination_namespace}'")
    } else {
        format!("repository '{repo_name}' already exists in your account")
    };
    ensure_repo_name_free(
        db,
        user_id,
        destination_org_id,
        repo_name,
        None,
        &conflict_message,
    )
    .await?;

    let source_path = repo_root.join(format!("{source_owner}/{repo_name}.git"));
    let target_path = repo_root.join(format!("{destination_namespace}/{repo_name}.git"));
    crate::storage_work::recorded(async {
        let creation_id = uuid::Uuid::new_v4().simple().to_string();
        let creation_journal = crate::deletion_recovery::journal_at(repo_root);
        // Before the clone: what is in this list, named by the clone and gone from
        // the source by the time it is copied, was removed in between.
        let stored_before_clone =
            crate::lfs::hold::SeenObjects::stored_by(db, source_repo.id).await?;
        // Nobody deletes from the source what the clone has yet to read. Waited for
        // before the fork is announced: who waits too long has begun nothing.
        let source_objects = super::objects::keep(repo_root, source_repo.id).await?;
        crate::deletion_recovery::open_repository_creation(
            &creation_journal,
            &creation_id,
            "repository fork",
            &target_path,
            user_id,
            destination_org_id,
            repo_name,
        )
        .await?;

        let source_path_for_clone = source_path.clone();
        let target_path_for_clone = target_path.clone();
        let repo_name_for_clone = repo_name.to_string();
        let namespace_for_clone = destination_namespace.clone();
        let work = crate::storage_work::current();
        let clone = crate::blocking::change_repository("cloning repository fork", move || {
            // Claim the path before anything answers for it. The guard below
            // removes the directory when the clone fails, and an occupied path is
            // a failed clone: created first, it destroyed the bytes of whoever got
            // there earlier — another fork or a creation whose row was still to
            // come. `git clone` accepts the empty directory this leaves it.
            let claimed = target_path_for_clone
                .parent()
                .context("target path has no parent directory")
                .and_then(|namespace_dir| {
                    std::fs::create_dir_all(namespace_dir)
                        .with_context(|| format!("failed to create directory: {namespace_dir:?}"))
                })
                .and_then(|()| match directory_name::create(&target_path_for_clone) {
                    Ok(made) => Ok(made),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        Err(crate::error::conflict(format!(
                        "repository storage for '{namespace_for_clone}/{repo_name_for_clone}' is \
                         already occupied"
                    )))
                    }
                    Err(error) => Err(crate::platform::fs::path_error(
                        "repository directory",
                        &target_path_for_clone,
                        &error,
                        crate::platform::fs::REPO_ROOT_HINT,
                    )),
                });
            let made = match claimed {
                Ok(made) => made,
                // Nothing was claimed, so the journal entry has nothing to name.
                Err(error) => return Ok(Err((error, true))),
            };
            let pending = UncommittedRepositoryStorage::new(
                target_path_for_clone.clone(),
                made,
                recreate_blocked_by(&repo_name_for_clone),
                work,
            );
            let clone_result = (|| -> Result<()> {
                // TODO(gix): Local bare clone - gix doesn't support local bare clone via
                // prepare_clone_bare. For now, use git CLI for local fork operations.
                let git = rg_git::cli_gateway::global_gateway()
                    .as_ref()
                    .map_err(|error| anyhow::anyhow!("{error}"))?;

                // The source is a clone *source*, so it goes through the URL form to
                // avoid Windows path issues. The target is a clone *destination*, which
                // git reads as a plain filesystem path and never as a URL: handed
                // `file:///…` it creates a literal `file:` directory under its own
                // working directory instead of the repository root. Canonicalizing it
                // is impossible in any case — the clone is what brings it into
                // existence — so resolve the parent `create_dir_all` just made and
                // re-append the name.
                let source_url = path_to_git_url(&source_path_for_clone)
                    .context("failed to convert source path to git URL")?;
                let target_dir = path_for_new_entry(&target_path_for_clone)
                    .context("failed to resolve fork target directory")?;
                let target_arg = target_dir.to_string_lossy();

                git.run(&["clone", "--bare", &source_url, &target_arg], None)
                    .context("git clone --bare failed")?
                    .ensure_success()?;
                Ok(())
            })();

            match clone_result {
                Ok(()) => Ok(Ok(pending)),
                Err(error) => {
                    let discarded = pending.discard();
                    Ok(Err((error, discarded)))
                }
            }
        });
        let cloned = source_objects.scope(clone).await?;
        drop(source_objects);
        let mut cloned = match cloned {
            Ok(cloned) => cloned,
            Err((error, storage_released)) => {
                if storage_released {
                    crate::deletion_recovery::close(&creation_journal, &creation_id).await;
                }
                return Err(error);
            }
        };
        // The journal and the existing DB rollback own the clone from here. Disarm
        // before the first DB await so cancellation keeps the same recovery
        // semantics as repository creation.
        let made = cloned.disarm();

        // LFS content lives outside Git: the clone above carried the pointer files
        // and nothing they point at (card_44bf421f18f2). Copied before there is a
        // row, so that nobody finds the fork, or forks it in turn, while its
        // objects are still on their way (card_a4d189b0974c). The directory this
        // request has just made is what keeps the name, and with it the
        // destination keys, from anybody else. A fork that cannot serve its
        // source's LFS files is not the fork that was asked for, so a failure ends
        // it.
        let copied = match crate::lfs::service::copy_repository_objects(
            db,
            blob_storage,
            repo_root,
            crate::lfs::service::LfsRepository {
                id: source_repo.id,
                owner: source_owner,
                name: repo_name,
            },
            crate::lfs::service::CopyDestination {
                owner: &destination_namespace,
                journal: &creation_journal,
                creation_id: &creation_id,
            },
            stored_before_clone,
            limits,
        )
        .await
        {
            Ok(copied) => copied,
            // The directory keeps the name of what is left, for recovery.
            Err(error) if deletion_recovery::left_bytes_behind(&error) => return Err(error),
            Err(error) => {
                if discard_unreferenced_repo_dir_blocking(
                    &target_path,
                    &made,
                    &recreate_blocked_by(repo_name),
                )
                .await
                {
                    crate::deletion_recovery::close(&creation_journal, &creation_id).await;
                }
                return Err(error);
            }
        };

        let now = Utc::now();
        let model = RepoActiveModel {
            owner_id: Set(user_id),
            name: Set(repo_name.to_string()),
            description: Set(source_repo.description.clone()),
            is_private: Set(source_repo.is_private),
            default_branch: Set(source_repo.default_branch.clone()),
            fork_id: Set(None),
            stars_count: Set(0),
            forks_count: Set(0),
            org_id: Set(destination_org_id),
            origin_repo_id: Set(Some(source_repo.id)),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
            ..Default::default()
        };

        // The clone is already at the forker's canonical path and this row is what
        // was supposed to point at it. Without the rollback the retry passes the
        // database check (still no row) and dies in `git clone` on "destination
        // path already exists" — for good, since nothing ever removes that
        // directory.
        //
        // And losing the namespace-unique race is the same outcome the free-name
        // check above reports, reached a moment later — answered in its words, not
        // as a server fault. Every other write failure stays an error; the clone is
        // discarded either way.
        //
        // Except for a COMMIT nobody confirmed: the row may be there and name all of
        // this. The journal entry is still open, and the recovery pass that reads it
        // looks for the row. A request cancelled during the COMMIT ends the same
        // way, since nothing here is undone by being dropped.
        let created =
            repo_ops::create_with_lfs_objects(db, Some(user_id), model, copied.rows()).await;
        let forked = match created {
            Ok(forked) => forked,
            Err(error)
                if deletion_recovery::left_for_recovery(
                    &error,
                    "repository fork",
                    &creation_id,
                ) =>
            {
                return Err(error);
            }
            Err(error) => {
                let name_taken = rg_db::is_unique_violation_anyhow(&error);
                let copies_settled = if name_taken {
                    // Whoever has the name has these keys, too, and may be relying
                    // on what is under them: the content is named by its hash, so
                    // it is right for them, and goes when their repository does.
                    tracing::warn!(
                        path = %target_path.display(),
                        "a fork lost its name to another repository; the LFS objects it had copied \
                         were left in place"
                    );
                    true
                } else {
                    copied.discard(blob_storage).await
                };
                // Until the copies are gone the directory keeps their name.
                if copies_settled
                    && discard_unreferenced_repo_dir_blocking(
                        &target_path,
                        &made,
                        &recreate_blocked_by(repo_name),
                    )
                    .await
                {
                    crate::deletion_recovery::close(&creation_journal, &creation_id).await;
                }
                return Err(if name_taken {
                    crate::error::conflict(conflict_message)
                } else {
                    error
                });
            }
        };

        if let Err(error) =
            crate::deletion_recovery::mark_committed(&creation_journal, &creation_id).await
        {
            tracing::warn!(
                repo_id = forked.id,
                path = %target_path.display(),
                error = %format!("{error:#}"),
                "repository fork committed, but its recovery entry could not be marked committed"
            );
        }

        // The third entrance into a namespace, and the same re-read the other two
        // make. The account behind `owner_id` and the destination organization can
        // each be claimed after the gate admitted this request but before its row
        // commits. Both markers must undo the fork or its bare clone can outlive the
        // row that names it (card_da1abc6074ac, card_9323f8041cef).
        if let Err(error) = namespace_still_accepts_repository(
            db,
            forked.owner_id,
            destination_org_id,
            &destination_namespace,
            repo_name,
            "not forked",
        )
        .await
        {
            return Err(undo_committed_fork(
                db,
                &forked,
                copied,
                blob_storage,
                &target_path,
                &made,
                &creation_journal,
                &creation_id,
                error,
            )
            .await);
        }

        crate::deletion_recovery::close(&creation_journal, &creation_id).await;

        // A counter, not the fork: the row and the clone are both in place by now,
        // so failing the request here would report a fork that actually happened as
        // a server error — and the retry would be refused as a duplicate.
        if let Err(error) = repo_ops::update_forks_count(db, source_repo.id).await {
            tracing::warn!(
                source_repo_id = source_repo.id,
                fork_repo_id = forked.id,
                error = %format!("{error:#}"),
                "fork count not updated — the source repository now under-reports its forks"
            );
        }

        Ok(ForkedRepo {
            repo: forked,
            owner_name: destination_namespace,
        })
    })
    .await
}

/// Take back a fork whose row has already committed, and return the error that
/// is the reason.
///
/// Rows first, so what they named is unreferenced before it goes, and the
/// directory last, because it is what keeps the name. A row that will not
/// delete is the worse failure — it names a destination the caller is about to
/// be told does not exist — so that error is the one returned.
// Wide by design: everything the fork had put in place by then.
#[allow(clippy::too_many_arguments)]
async fn undo_committed_fork(
    db: &DatabaseConnection,
    forked: &rg_db::entities::repository::Model,
    copied: crate::lfs::service::CopiedObjects,
    blob_storage: &dyn BlobStorage,
    target_path: &std::path::Path,
    made: &DirectoryId,
    creation_journal: &dyn BlobStorage,
    creation_id: &str,
    reason: anyhow::Error,
) -> anyhow::Error {
    if let Err(rollback_error) = repo_ops::delete_with_lfs_objects(db, forked.id).await {
        tracing::error!(
            repo_id = forked.id,
            owner_id = forked.owner_id,
            reason = %format!("{reason:#}"),
            error = %format!("{rollback_error:#}"),
            "a repository was forked into a namespace that is being deleted, and removing the \
             row failed — it now names a destination that is gone"
        );
        return rollback_error;
    }
    // Until the copies are gone the directory keeps their name.
    if copied.discard(blob_storage).await
        && discard_unreferenced_repo_dir_blocking(
            target_path,
            made,
            &recreate_blocked_by(&forked.name),
        )
        .await
    {
        crate::deletion_recovery::close(creation_journal, creation_id).await;
    }
    reason
}

/// One fork together with the namespace needed to address it over HTTP.
#[derive(Debug)]
pub struct ForkSummary {
    pub repo: rg_db::entities::repository::Model,
    pub owner_name: String,
}

/// List the forks of a repository that `viewer_id` (`None` = anonymous) may
/// read. Forks the viewer cannot read are neither listed nor counted.
pub async fn list_forks(
    db: &DatabaseConnection,
    repo_id: i64,
    viewer_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<ForkSummary>, i64)> {
    let (forks, total) =
        repo_ops::list_forks_visible_to(db, repo_id, viewer_id, offset, limit).await?;
    let owner_names = futures::future::join_all(
        forks
            .iter()
            .map(|fork| repository_namespace_name(db, fork.owner_id, fork.org_id)),
    )
    .await;

    let forks = forks
        .into_iter()
        .zip(owner_names)
        .map(|(repo, owner_name)| {
            Ok(ForkSummary {
                repo,
                owner_name: owner_name?,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok((forks, total))
}

/// Transfer a repository to a new owner.
///
/// The check here is on the *source*: only its owner may give it away. Whether
/// the caller may put a repository into `new_owner/` at all is the destination
/// namespace's question, and it is answered by the route's `NamespaceCreate`
/// gate in `rg-http` — the same rule `create_repo` applies to its `org` field,
/// stated once there rather than a second time here.
///
/// `audit` is the line about it in the audit log, written with the row: a
/// transfer that happened is in the log, whoever finished it.
#[allow(
    clippy::too_many_arguments,
    reason = "the service boundary receives the explicit database, source and destination namespaces, Git root, and independently configured blob and OCI backends so callers cannot accidentally transfer only one storage domain"
)]
pub async fn transfer_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    user_id: i64,
    owner: &str,
    repo_name: &str,
    new_owner: &str,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    audit: &AuditEvent,
) -> Result<rg_db::entities::repository::Model> {
    transfer_repo_with_after_commit(
        db,
        repo_id,
        user_id,
        owner,
        repo_name,
        new_owner,
        repo_root,
        blob_storage,
        oci_storage,
        audit,
        || async {},
    )
    .await
}

/// [`transfer_repo`], taking away what goes on working for those whose access the
/// repository leaves behind with its namespace ([`left_access::by_transfer`]), all of
/// it or nothing. Returns what was taken as well.
///
/// [`left_access::by_transfer`]: crate::left_access::by_transfer
#[allow(clippy::too_many_arguments, reason = "what transfer_repo takes")]
pub async fn transfer_repo_with_left_access(
    db: &DatabaseConnection,
    repo_id: i64,
    user_id: i64,
    owner: &str,
    repo_name: &str,
    new_owner: &str,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    audit: &AuditEvent,
) -> Result<(
    rg_db::entities::repository::Model,
    Vec<crate::left_access::Left>,
)> {
    let taken = Taken::default();
    let moved = rebind_repository_with_after_commit(
        db,
        repo_id,
        Some(user_id),
        owner,
        repo_name,
        new_owner,
        None,
        &RepoSettingsChange {
            by: Some(Asker::Owner(user_id)),
            ..Default::default()
        },
        repo_root,
        blob_storage,
        oci_storage,
        audit,
        Some(&taken),
        || async {},
    )
    .await?;
    let taken = taken.into_inner().unwrap_or_else(|held| held.into_inner());
    Ok((moved, taken))
}

/// The transfer implementation with one deliberately narrow observation point
/// after the ownership transaction commits.
///
/// Production passes a ready future. Tests use the seam to prove that a delete
/// completing before the HTTP reply cannot retroactively turn a committed
/// transfer into an error and trigger compensation of bytes the deleter owns.
#[allow(
    clippy::too_many_arguments,
    reason = "the production wrapper supplies every storage domain plus the commit observer used to pin the transfer/delete ordering"
)]
async fn transfer_repo_with_after_commit<F, Fut>(
    db: &DatabaseConnection,
    repo_id: i64,
    user_id: i64,
    owner: &str,
    repo_name: &str,
    new_owner: &str,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    audit: &AuditEvent,
    after_commit: F,
) -> Result<rg_db::entities::repository::Model>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    rebind_repository_with_after_commit(
        db,
        repo_id,
        Some(user_id),
        owner,
        repo_name,
        new_owner,
        // A transfer keeps the repository's own name, as its row spells it —
        // not as the request happened to (card_3f1936e7d4a7).
        None,
        &RepoSettingsChange {
            by: Some(Asker::Owner(user_id)),
            ..Default::default()
        },
        repo_root,
        blob_storage,
        oci_storage,
        audit,
        None,
        after_commit,
    )
    .await
}

/// The settings a repository administrator edits in place.
#[derive(Debug, Default)]
pub struct RepoSettingsChange {
    /// Who asks, see [`repo_ops::SettingsUpdate::by`].
    pub by: Option<Asker>,
    /// `Some(None)` clears the description.
    pub description: Option<Option<String>>,
    pub is_private: Option<bool>,
    pub default_branch: Option<String>,
    /// The line of the audit log for a visibility that does change.
    pub visibility_audit: Option<AuditEvent>,
}

impl RepoSettingsChange {
    /// Refuse what cannot be set, before anything is.
    fn check(&self) -> Result<()> {
        if let Some(Some(description)) = &self.description {
            if description.chars().count() > MAX_REPO_DESCRIPTION_CHARS {
                return Err(crate::error::invalid_request(format!(
                    "description is longer than {MAX_REPO_DESCRIPTION_CHARS} characters"
                )));
            }
        }
        if let Some(branch) = self.default_branch.as_deref() {
            if rg_git::refname::validate_refname(&format!("refs/heads/{branch}")).is_err() {
                return Err(crate::error::invalid_request(format!(
                    "branch '{branch}' does not exist in this repository"
                )));
            }
        }
        Ok(())
    }

    /// What of it goes into the row, once `HEAD` is at `default_branch`.
    fn in_the_row(&self, default_branch: Option<String>) -> repo_ops::SettingsUpdate {
        repo_ops::SettingsUpdate {
            by: self.by,
            description: self
                .description
                .clone()
                .map(|description| description.filter(|text| !text.trim().is_empty())),
            is_private: self.is_private,
            default_branch,
            visibility_audit: self.visibility_audit.as_ref().map(AuditEvent::entry),
        }
    }
}

/// Keep the Git move, row write and any compensation in one owned task. The
/// request may disappear while the database is waiting; its waiter must not
/// own the only code that can put HEAD back after a failed write. The OS lock
/// serializes this cross-store operation across server processes, including
/// the fresh row read and a failed writer's compensation.
pub(crate) async fn lock_default_branch(repo_path: &std::path::Path) -> Result<std::fs::File> {
    // Imports replace the entire bare repository directory by rename. A lock
    // file inside it would then protect the retired inode while the importer
    // and a settings request lock a different file at the same path.
    let name = repo_path
        .file_name()
        .context("repository path has no name")?;
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(name);
    lock_name.push(".default-branch.lock");
    let lock_path = repo_path.with_file_name(lock_name);
    crate::blocking::run_blocking_git("lock repository default branch", move || {
        use std::fs::OpenOptions;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("open default branch lock: {lock_path:?}"))?;
        file.lock()
            .with_context(|| format!("lock repository default branch: {lock_path:?}"))?;
        Ok(file)
    })
    .await
}

/// Adopt an unborn HEAD under the same process-wide lock as settings changes.
/// The task owns the lock, Git move, row write and compensation even if the
/// request that noticed the first branch disappears while the row is waiting.
pub(crate) async fn adopt_unborn_default_branch_with<C, W, WFut>(
    repo_path: std::path::PathBuf,
    choose: C,
    write_row: W,
) -> Result<Option<String>>
where
    C: FnOnce(&std::path::Path) -> Result<Option<String>> + Send + 'static,
    W: FnOnce(String) -> WFut + Send + 'static,
    WFut: std::future::Future<Output = Result<bool>> + Send + 'static,
{
    tokio::spawn(async move {
        let _lock = lock_default_branch(&repo_path).await?;
        let path = repo_path.clone();
        let adoption = crate::blocking::run_blocking_git("adopt unborn repository HEAD", move || {
            let Some(branch) = choose(&path)? else {
                return Ok(None);
            };
            let previous = rg_git::ref_advertisement::collect(&path)?
                .head_target
                .context("unborn repository HEAD has no symbolic target")?;
            let git = rg_git::repository::open(&path)
                .with_context(|| format!("could not open repository at {}", path.display()))?;
            set_bare_repo_head_to_branch(&git, &branch)?;
            Ok(Some((branch, previous)))
        })
        .await?;
        let Some((branch, previous)) = adoption else {
            return Ok(None);
        };
        match write_row(branch.clone()).await {
            Ok(true) => Ok(Some(branch)),
            outcome => {
                let path = repo_path.clone();
                if let Err(error) = crate::blocking::run_blocking_git(
                    "restore unborn repository HEAD",
                    move || {
                        let git = rg_git::cli_gateway::global_gateway()
                            .as_ref()
                            .map_err(|error| anyhow::anyhow!("{error}"))?;
                        git.run(&["symbolic-ref", "HEAD", &previous], Some(&path))?
                            .ensure_success()?;
                        Ok(())
                    },
                )
                .await
                {
                    tracing::warn!(error = %format!("{error:#}"), "could not restore unborn HEAD after row write failed");
                }
                match outcome {
                    Ok(false) => Err(crate::error::not_found("repository")),
                    Err(error) => Err(error),
                    Ok(true) => unreachable!(),
                }
            }
        }
    })
    .await
    .context("unborn HEAD adoption task failed")?
}

/// [`adopt_unborn_default_branch_with`] for repository `repo_id`, which stays where
/// it is until its `HEAD` and its row agree. `choose` names the branch, if there is
/// one to adopt.
///
/// A rename under way is waited for, as by an upload: nobody asks a second time,
/// and `HEAD` would stay at a branch that does not exist. The repository's lock
/// comes first and [`lock_default_branch`] second, as in a rename.
pub(crate) async fn adopt_unborn_default_branch<C>(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
    choose: C,
) -> Result<Option<String>>
where
    C: FnOnce(&std::path::Path) -> Result<Option<String>> + Send + 'static,
{
    let (owner, name) = repository_identity(db, repo_id).await?;
    // Nearly every push comes here with nothing to adopt, and holding the
    // repository for that would refuse a rename that is asked for just then.
    // Whatever cannot be read here is looked at where the repository is held.
    if has_born_head(repo_root.join(format!("{owner}/{name}.git")))
        .await
        .unwrap_or(false)
    {
        return Ok(None);
    }
    // Asked for here: a task of its own does not know what lock this one is under.
    let place = keep_storage_for_upload(db, repo_root, repo_id).await?;
    let repo_path = repo_root.join(format!("{}/{}.git", place.owner, place.name));
    let (db, repo_root) = (db.clone(), repo_root.to_path_buf());
    tokio::spawn(async move {
        let row = db.clone();
        let adopted =
            adopt_unborn_default_branch_with(repo_path, choose, move |branch| async move {
                repo_ops::set_default_branch(&row, repo_id, &branch).await
            })
            .await;
        // `HEAD` was put back, and the row may have been written all the same, its
        // answer lost.
        if adopted.is_err() {
            if let Err(error) = settle_head(&db, &repo_root, repo_id).await {
                tracing::warn!(
                    repo_id,
                    error = %format!("{error:#}"),
                    "not known which default branch a first push has left; it is asked again"
                );
                let delays = HEAD_SETTLING_DELAYS_SECS.map(std::time::Duration::from_secs);
                tokio::spawn(settle_head_later(db, repo_root, repo_id, delays));
            }
        }
        // Not before `HEAD` was put back, should the row not have been written.
        drop(place);
        adopted
    })
    .await
    .context("unborn HEAD adoption task failed")?
}

/// Whether the branch `HEAD` names has a commit, once nobody is changing it.
async fn has_born_head(repo_path: std::path::PathBuf) -> Result<bool> {
    let _lock = lock_default_branch(&repo_path).await?;
    crate::blocking::run_blocking_git("look for an unborn repository HEAD", move || {
        Ok(rg_git::ref_advertisement::collect(&repo_path)?
            .head_oid
            .is_some())
    })
    .await
}

/// Put `HEAD` at the default branch the row of `repo_id` names, if there is such
/// a branch, after a change of it that may or may not have reached the row.
///
/// If there is none and the one at `HEAD` has a commit, that one goes into the
/// row: a first push made it and got no further.
///
/// The caller holds the repository's lock. An error says that the database did not
/// answer, and asking again helps. A repository git cannot work with is only
/// logged.
pub(crate) async fn settle_head(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
) -> Result<()> {
    let row = async || {
        let row = rg_db::read_decided::<rg_db::entities::repository::Entity>(db, repo_id).await?;
        anyhow::Ok(row.filter(|row| row.deleted_at.is_none()))
    };
    let Some(repo) = row().await? else {
        return Ok(());
    };
    let owner = repository_namespace_name(db, repo.owner_id, repo.org_id).await?;
    let repo_path = repo_root.join(format!("{owner}/{}.git", repo.name));
    let settled = async {
        if !tokio::fs::try_exists(&repo_path).await? {
            return anyhow::Ok(HeadAndRow::Agree);
        }
        let _lock = lock_default_branch(&repo_path).await?;
        // Whoever had that lock may have changed the row.
        let Some(repo) = row().await.context(RowUnsettled)? else {
            return Ok(HeadAndRow::Agree);
        };
        let done = crate::blocking::run_blocking_git("settle repository HEAD", move || {
            let found = rg_git::ref_advertisement::collect(&repo_path)?;
            let at_head = found
                .head_target
                .as_deref()
                .and_then(|name| name.strip_prefix("refs/heads/"));
            if at_head == Some(repo.default_branch.as_str()) {
                return Ok(HeadAndRow::Agree);
            }
            if try_get_branch_sha(&repo_path, &repo.default_branch)?.is_none() {
                return Ok(match at_head {
                    Some(branch) if found.head_oid.is_some() => {
                        HeadAndRow::RowFollows(branch.to_string())
                    }
                    _ => HeadAndRow::Agree,
                });
            }
            let git = rg_git::repository::open(&repo_path)
                .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
            set_bare_repo_head_to_branch(&git, &repo.default_branch)?;
            Ok(HeadAndRow::HeadFollowed)
        })
        .await?;
        if let HeadAndRow::RowFollows(branch) = &done {
            repo_ops::set_default_branch(db, repo_id, branch)
                .await
                .context(RowUnsettled)?;
        }
        Ok(done)
    };
    match settled.await {
        Ok(HeadAndRow::HeadFollowed) => tracing::info!(
            repo_id,
            "HEAD is back at the default branch the repository's row names"
        ),
        Ok(HeadAndRow::RowFollows(branch)) => tracing::info!(
            repo_id,
            branch,
            "the repository's row names the branch HEAD is at, the one it named does not exist"
        ),
        Ok(HeadAndRow::Agree) => {}
        Err(error) if error.is::<RowUnsettled>() => return Err(error),
        Err(error) => tracing::warn!(
            repo_id,
            error = %format!("{error:#}"),
            "could not find out whether HEAD is at the default branch, or put it there; until \
             that branch is chosen again a clone may check out another one"
        ),
    }
    Ok(())
}

/// What [`settle_head`] made of the two places that name the default branch.
enum HeadAndRow {
    /// They name one already, or there is nothing to choose by.
    Agree,
    HeadFollowed,
    /// The row has yet to be written: it is to name this branch.
    RowFollows(String),
}

/// Marks an error of [`settle_head`] that comes from the database.
#[derive(Debug, thiserror::Error)]
#[error("the row that names the default branch could not be read or written")]
struct RowUnsettled;

/// [`settle_head`] for whoever has no lock of the repository yet. Refused as a
/// conflict while it is being moved, deleted or imported into.
pub(super) async fn settle_head_in_place(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo_id: i64,
) -> Result<()> {
    let _place = keep_storage_in_place(db, repo_root, repo_id).await?;
    settle_head(db, repo_root, repo_id).await
}

/// How long to wait before each question about a default branch whose row may or
/// may not have been written. The database has just failed to answer twice.
const HEAD_SETTLING_DELAYS_SECS: [u64; 7] = [1, 5, 15, 60, 300, 900, 1800];

/// [`settle_head`] once the database answers again, for a change of the default
/// branch alone. Only a move leaves a journal entry, and
/// [`super::settle_default_branches`] does not come round before the next day.
async fn settle_head_later(
    db: DatabaseConnection,
    repo_root: std::path::PathBuf,
    repo_id: i64,
    delays: impl IntoIterator<Item = std::time::Duration>,
) {
    for delay in delays {
        tokio::time::sleep(delay).await;
        match settle_head_in_place(&db, &repo_root, repo_id).await {
            Ok(()) => return,
            Err(error) if error.is::<crate::error::NotFound>() => return,
            Err(error) => tracing::warn!(
                repo_id,
                error = %format!("{error:#}"),
                "still not known which default branch a repository has; HEAD stays where it is"
            ),
        }
    }
    tracing::error!(
        repo_id,
        "gave up on finding out which default branch a repository has; choosing it again puts \
         HEAD right"
    );
}

/// Do `write`, which changes the row of the repository, with its `HEAD` moved to
/// `branch` before and put back if it fails. `write` is told the branch it has to
/// store, if there is one to store, and answers `None` when the row is gone.
async fn write_with_default_branch<T, W, WFut>(
    db: &DatabaseConnection,
    repo_id: i64,
    repo_path: &std::path::Path,
    branch: Option<String>,
    write: W,
) -> Result<T>
where
    W: FnOnce(Option<String>) -> WFut,
    WFut: std::future::Future<Output = Result<Option<T>>>,
{
    let mut write = Some(write);
    let mut written = None;
    if let Some(branch) = branch {
        let (write, written) = (&mut write, &mut written);
        change_default_branch_with(
            repo_path.to_path_buf(),
            branch,
            || async {
                repo_ops::find_by_id(db, repo_id)
                    .await?
                    .map(|repo| repo.default_branch)
                    .ok_or_else(|| crate::error::not_found("repository"))
            },
            |branch| async move {
                let write = write.take().context("the row is written once")?;
                *written = write(Some(branch)).await?;
                Ok(written.is_some())
            },
        )
        .await?;
    }
    // It is the default branch already, or none was asked for.
    if let Some(write) = write {
        written = write(None).await?;
    }
    written.ok_or_else(|| crate::error::not_found("repository"))
}

async fn change_default_branch_with<R, RFut, W, WFut>(
    repo_path: std::path::PathBuf,
    branch: String,
    read_row: R,
    write_row: W,
) -> Result<()>
where
    R: FnOnce() -> RFut,
    RFut: std::future::Future<Output = Result<String>>,
    W: FnOnce(String) -> WFut,
    WFut: std::future::Future<Output = Result<bool>>,
{
    let _lock = lock_default_branch(&repo_path).await?;

    // The request's repository model predates the lock. A second settings
    // change may have completed while this task waited to acquire it.
    let previous = read_row().await?;
    if previous == branch {
        return Ok(());
    }
    let path = repo_path.clone();
    let new_branch = branch.clone();
    crate::blocking::run_blocking_git("set repository default HEAD", move || {
        if try_get_branch_sha(&path, &new_branch)?.is_none() {
            return Err(crate::error::invalid_request(format!(
                "branch '{new_branch}' does not exist in this repository"
            )));
        }
        let git = rg_git::repository::open(&path)
            .with_context(|| format!("failed to open repository: {path:?}"))?;
        set_bare_repo_head_to_branch(&git, &new_branch)
    })
    .await?;

    match write_row(branch).await {
        Ok(true) => Ok(()),
        outcome => {
            if let Err(error) =
                crate::blocking::run_blocking_git("restore repository default HEAD", move || {
                    let git = rg_git::repository::open(&repo_path)
                        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
                    set_bare_repo_head_to_branch(&git, &previous)
                })
                .await
            {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "the default branch change failed and HEAD could not be put back"
                );
            }
            match outcome {
                Ok(false) => Err(crate::error::not_found("repository")),
                Err(error) => Err(error),
                Ok(true) => unreachable!(),
            }
        }
    }
}

#[cfg(test)]
mod default_branch_change_tests {
    use super::{adopt_unborn_default_branch_with, change_default_branch_with};
    use std::path::Path;

    #[tokio::test]
    async fn default_branch_lock_survives_import_replacing_the_repo_directory() {
        let (_temp, bare) = branches();
        let first = super::lock_default_branch(&bare).await.unwrap();
        std::fs::rename(&bare, bare.with_extension("retired")).unwrap();
        std::fs::create_dir(&bare).unwrap();
        let mut second =
            tokio::spawn(async move { super::lock_default_branch(&bare).await.unwrap() });
        crate::test_support::assert_task_stays_blocked(
            &mut second,
            "a replacement repo directory bypassed the default-branch lock",
        )
        .await;
        drop(first);
        second.await.unwrap();
    }

    fn git(args: &[&str], cwd: Option<&Path>) {
        rg_git::cli_gateway::global_gateway()
            .as_ref()
            .expect("git gateway")
            .run_with_env(
                args,
                cwd,
                &[
                    ("GIT_AUTHOR_NAME", "test"),
                    ("GIT_AUTHOR_EMAIL", "test@example.com"),
                    ("GIT_COMMITTER_NAME", "test"),
                    ("GIT_COMMITTER_EMAIL", "test@example.com"),
                ],
            )
            .expect("run git")
            .ensure_success()
            .expect("git succeeds");
    }

    fn branches() -> (tempfile::TempDir, std::path::PathBuf) {
        let temp = tempfile::tempdir().expect("temporary repository");
        let source = temp.path().join("source");
        let bare = temp.path().join("bare.git");
        git(
            &["init", "--initial-branch=main", source.to_str().unwrap()],
            None,
        );
        git(&["commit", "--allow-empty", "-m", "seed"], Some(&source));
        git(&["branch", "dev"], Some(&source));
        git(&["branch", "release"], Some(&source));
        git(
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            None,
        );
        (temp, bare)
    }

    fn head(path: &Path) -> String {
        std::fs::read_to_string(path.join("HEAD"))
            .expect("read bare HEAD")
            .trim()
            .to_string()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_row_write_restores_head() {
        let (_temp, bare) = branches();
        let error = change_default_branch_with(
            bare.clone(),
            "dev".into(),
            || async { Ok("main".into()) },
            |_| async { anyhow::bail!("database write failed") },
        )
        .await
        .expect_err("row write must fail");
        assert!(format!("{error:#}").contains("database write failed"));
        assert_eq!(head(&bare), "ref: refs/heads/main");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelling_the_request_does_not_cancel_head_compensation() {
        let (_temp, bare) = branches();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let path = bare.clone();
        let request = tokio::spawn(async move {
            tokio::spawn(change_default_branch_with(
                path,
                "dev".into(),
                || async { Ok("main".into()) },
                move |_| async move {
                    entered_tx.send(()).expect("signal database write");
                    release_rx.await.expect("release database write");
                    anyhow::bail!("database write failed")
                },
            ))
            .await
        });
        entered_rx
            .await
            .expect("database write starts after HEAD moves");
        assert_eq!(head(&bare), "ref: refs/heads/dev");
        request.abort();
        assert!(request
            .await
            .expect_err("request was aborted")
            .is_cancelled());
        release_tx.send(()).expect("release detached change");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while head(&bare) != "ref: refs/heads/main" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("HEAD is restored after the request disappears");
    }

    #[tokio::test]
    async fn parallel_default_branch_changes_serialize_git_row_and_compensation() {
        use std::sync::Arc;
        use std::time::Duration;

        for first_fails in [false, true] {
            let (_temp, bare) = branches();
            let row = Arc::new(tokio::sync::Mutex::new("main".to_string()));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let first_path = bare.clone();
            let first_read = row.clone();
            let first_write = row.clone();
            let first = tokio::spawn(async move {
                change_default_branch_with(
                    first_path,
                    "dev".into(),
                    move || async move { Ok(first_read.lock().await.clone()) },
                    move |branch| async move {
                        entered_tx.send(()).expect("first writer entered");
                        release_rx.await.expect("release first writer");
                        if first_fails {
                            anyhow::bail!("first row write failed");
                        }
                        *first_write.lock().await = branch;
                        Ok(true)
                    },
                )
                .await
            });
            entered_rx.await.expect("first HEAD moved before row write");
            assert_eq!(head(&bare), "ref: refs/heads/dev");

            let second_path = bare.clone();
            let second_read = row.clone();
            let second_write = row.clone();
            let mut second = tokio::spawn(async move {
                change_default_branch_with(
                    second_path,
                    "release".into(),
                    move || async move { Ok(second_read.lock().await.clone()) },
                    move |branch| async move {
                        *second_write.lock().await = branch;
                        Ok(true)
                    },
                )
                .await
            });
            match tokio::time::timeout(Duration::from_millis(200), &mut second).await {
                Err(_still_parked) => {}
                Ok(Ok(result)) => {
                    panic!("second writer finished before the lock was released: {result:?}")
                }
                Ok(Err(join_error)) => {
                    panic!("second writer panicked before the lock was released: {join_error}")
                }
            }
            assert_eq!(head(&bare), "ref: refs/heads/dev");
            assert_eq!(*row.lock().await, "main");

            release_tx.send(()).expect("release first writer");
            let first_result = first.await.expect("first task joins");
            assert_eq!(first_result.is_err(), first_fails);
            second
                .await
                .expect("second task joins")
                .expect("second wins");
            assert_eq!(head(&bare), "ref: refs/heads/release");
            assert_eq!(*row.lock().await, "release");
        }
    }

    #[tokio::test]
    async fn first_push_adoption_and_settings_change_share_the_git_row_lock() {
        use std::sync::Arc;

        let (_temp, bare) = branches();
        git(&["symbolic-ref", "HEAD", "refs/heads/unborn"], Some(&bare));
        let row = Arc::new(tokio::sync::Mutex::new("unborn".to_string()));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let first_row = row.clone();
        let first = tokio::spawn(adopt_unborn_default_branch_with(
            bare.clone(),
            |_| Ok(Some("dev".to_string())),
            move |branch| async move {
                entered_tx.send(()).expect("adoption reached the row write");
                release_rx.await.expect("release adoption");
                *first_row.lock().await = branch;
                Ok(true)
            },
        ));
        entered_rx.await.expect("adoption moved HEAD");
        assert_eq!(head(&bare), "ref: refs/heads/dev");
        assert_eq!(*row.lock().await, "unborn");

        let second_read = row.clone();
        let second_write = row.clone();
        let mut second = tokio::spawn(change_default_branch_with(
            bare.clone(),
            "release".into(),
            move || async move { Ok(second_read.lock().await.clone()) },
            move |branch| async move {
                *second_write.lock().await = branch;
                Ok(true)
            },
        ));
        crate::test_support::assert_task_stays_blocked(
            &mut second,
            "settings changed HEAD before the first-push row write",
        )
        .await;
        release_tx.send(()).expect("release adoption row write");
        assert_eq!(
            first
                .await
                .expect("adoption joins")
                .expect("adoption succeeds"),
            Some("dev".into())
        );
        second
            .await
            .expect("settings joins")
            .expect("settings succeeds");
        assert_eq!(head(&bare), "ref: refs/heads/release");
        assert_eq!(*row.lock().await, "release");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_first_push_row_write_restores_the_unborn_head() {
        let (_temp, bare) = branches();
        git(&["symbolic-ref", "HEAD", "refs/heads/unborn"], Some(&bare));
        let error = adopt_unborn_default_branch_with(
            bare.clone(),
            |_| Ok(Some("dev".to_string())),
            |_| async { anyhow::bail!("row write failed") },
        )
        .await
        .expect_err("row failure must propagate");
        assert!(format!("{error:#}").contains("row write failed"));
        assert_eq!(head(&bare), "ref: refs/heads/unborn");
    }

    async fn adoption_and_settings_with_database(db: sea_orm::DatabaseConnection) {
        use sea_orm::{ConnectionTrait, TransactionTrait};
        use std::time::Duration;

        let suffix = uuid::Uuid::new_v4().simple().to_string();
        let owner = rg_db::ops::user_ops::create_user(
            &db,
            &format!("adopt{suffix}"),
            &format!("adopt{suffix}@example.invalid"),
            "unused",
            "Owner",
        )
        .await
        .expect("create owner");
        let repo = rg_db::ops::repo_ops::create(
            &db,
            rg_db::entities::repository::ActiveModel {
                owner_id: sea_orm::Set(owner.id),
                name: sea_orm::Set("adoption-race".into()),
                is_private: sea_orm::Set(false),
                default_branch: sea_orm::Set("unborn".into()),
                stars_count: sea_orm::Set(0),
                forks_count: sea_orm::Set(0),
                created_at: sea_orm::Set(chrono::Utc::now()),
                updated_at: sea_orm::Set(chrono::Utc::now()),
                ..Default::default()
            },
        )
        .await
        .expect("create repository row");
        let (temp, cloned) = branches();
        let bare = temp
            .path()
            .join(format!("{}/adoption-race.git", owner.username));
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        std::fs::rename(cloned, &bare).unwrap();
        git(&["symbolic-ref", "HEAD", "refs/heads/unborn"], Some(&bare));

        let held = db.begin().await.expect("hold row writer");
        held.execute_raw(sea_orm::Statement::from_sql_and_values(
            db.get_database_backend(),
            rg_db::prepare_sql(
                db.get_database_backend(),
                "UPDATE repositories SET updated_at = updated_at WHERE id = ?",
            ),
            [repo.id.into()],
        ))
        .await
        .expect("lock repository row");

        let first_db = db.clone();
        let repo_id = repo.id;
        let first = tokio::spawn(adopt_unborn_default_branch_with(
            bare.clone(),
            |_| Ok(Some("dev".to_string())),
            move |branch| async move {
                rg_db::ops::repo_ops::set_default_branch(&first_db, repo_id, &branch).await
            },
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while head(&bare) != "ref: refs/heads/dev" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("adoption reaches the blocked row write");

        let second_db = db.clone();
        let second_root = temp.path().to_path_buf();
        let second_repo = repo.clone();
        let mut second = tokio::spawn(async move {
            super::update_repo_settings(
                &second_db,
                &second_root,
                &second_repo,
                super::RepoSettingsChange {
                    default_branch: Some("release".into()),
                    ..Default::default()
                },
            )
            .await
        });
        crate::test_support::assert_task_stays_blocked(
            &mut second,
            "settings changed HEAD before the first-push row write",
        )
        .await;
        held.rollback().await.expect("release row lock");
        assert_eq!(
            first
                .await
                .expect("adoption joins")
                .expect("adoption succeeds"),
            Some("dev".into())
        );
        second
            .await
            .expect("settings joins")
            .expect("settings succeeds");
        assert_eq!(head(&bare), "ref: refs/heads/release");
        assert_eq!(
            rg_db::ops::repo_ops::find_by_id(&db, repo.id)
                .await
                .expect("read row")
                .expect("row exists")
                .default_branch,
            "release"
        );
    }

    /// The answer to a `COMMIT` can be lost although it went through. `HEAD` goes
    /// back to where it was only if the row did not follow it.
    #[tokio::test]
    async fn a_lost_answer_about_the_settings_is_settled_by_the_row() {
        let directory = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("test.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 3)
            .await
            .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let owner =
            rg_db::ops::user_ops::create_user(&db, "lost", "lost@example.invalid", "", "Lost")
                .await
                .unwrap();
        let repo = super::create_repo(&db, owner.id, "answer", None, false, directory.path(), None)
            .await
            .unwrap();
        let dev = rg_db::ops::repo_ops::SettingsUpdate {
            default_branch: Some("dev".into()),
            ..Default::default()
        };
        let lost = || anyhow::anyhow!("connection reset").context(rg_db::CommitOutcomeUnknown);
        let settled = async |answer| super::settings_written(&db, repo.id, &dev, answer).await;

        assert!(settled(Err(lost())).await.is_err(), "the row is as it was");
        assert!(rg_db::ops::repo_ops::update_settings(&db, repo.id, &dev)
            .await
            .unwrap());
        assert!(settled(Err(lost())).await.unwrap(), "the row has changed");
        let refused = settled(Err(anyhow::anyhow!("refused"))).await;
        assert!(refused.is_err(), "an error from before the COMMIT is final");
    }

    /// `alice/site` with branches `main`, `dev` and `release`, and `HEAD` at `main`
    /// like the row.
    async fn repository_with_branches(
        name: &str,
    ) -> (tempfile::TempDir, sea_orm::DatabaseConnection, i64) {
        let (temp, cloned) = branches();
        let url = format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("test.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 3)
            .await
            .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let email = format!("{name}@example.invalid");
        let owner = rg_db::ops::user_ops::create_user(&db, name, &email, "", name)
            .await
            .unwrap();
        let repo = super::create_repo(&db, owner.id, "site", None, false, temp.path(), None)
            .await
            .unwrap();
        let bare = temp.path().join(format!("{name}/site.git"));
        std::fs::remove_dir_all(&bare).unwrap();
        std::fs::rename(cloned, &bare).unwrap();
        (temp, db, repo.id)
    }

    /// card_2a083092d89e: the first push comes while the repository is renamed. It
    /// waits for that, and `HEAD` and the row name the branch at the new address.
    #[tokio::test]
    async fn a_first_push_waits_for_a_rename_to_choose_the_default_branch() {
        use crate::operation_lock::{self, Subject};
        use sea_orm::{ActiveModelTrait as _, IntoActiveModel as _};

        let (temp, db, repo_id) = repository_with_branches("pusher").await;
        let root = temp.path().to_path_buf();
        let old = root.join("pusher/site.git");
        git(&["symbolic-ref", "HEAD", "refs/heads/unborn"], Some(&old));

        let rename = operation_lock::take(&root, Subject::Repository(repo_id))
            .await
            .unwrap();
        let mut push = tokio::spawn({
            let (db, root) = (db.clone(), root.clone());
            async move {
                super::adopt_unborn_default_branch(&db, &root, repo_id, |_| {
                    Ok(Some("dev".to_string()))
                })
                .await
            }
        });
        crate::test_support::assert_task_stays_blocked(
            &mut push,
            "the first push chose a default branch in the middle of a rename",
        )
        .await;
        assert_eq!(head(&old), "ref: refs/heads/unborn");
        let new = root.join("pusher/moved.git");
        std::fs::rename(&old, &new).unwrap();
        let row = rg_db::ops::repo_ops::find_by_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        let mut row = row.into_active_model();
        row.name = sea_orm::Set("moved".into());
        row.update(&db).await.unwrap();
        drop(rename);

        assert_eq!(push.await.unwrap().unwrap().as_deref(), Some("dev"));
        assert_eq!(head(&new), "ref: refs/heads/dev");
        let row = rg_db::ops::repo_ops::find_by_id(&db, repo_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.default_branch, "dev");
    }

    /// card_71f0f67008a8: the row was written and the answer to that was an error.
    /// The trigger gives the error, and the row has the branch from before.
    #[tokio::test]
    async fn head_follows_the_row_after_a_first_push_that_had_no_answer() {
        use sea_orm::ConnectionTrait as _;

        let (temp, db, repo_id) = repository_with_branches("noanswer").await;
        let bare = temp.path().join("noanswer/site.git");
        git(&["symbolic-ref", "HEAD", "refs/heads/unborn"], Some(&bare));
        let adopt = || {
            super::adopt_unborn_default_branch(&db, temp.path(), repo_id, |_| {
                Ok(Some("dev".to_string()))
            })
        };
        for (row, expected) in [("unborn", "unborn"), ("dev", "dev")] {
            assert!(rg_db::ops::repo_ops::set_default_branch(&db, repo_id, row)
                .await
                .unwrap());
            // A name of its own each time: a connection that read the schema before
            // the last one was dropped would say that there is one by that name.
            db.execute_unprepared(&format!(
                "CREATE TRIGGER no_answer_{row} BEFORE UPDATE OF default_branch ON repositories \
                 BEGIN SELECT RAISE(ABORT, 'no answer'); END",
            ))
            .await
            .unwrap();
            adopt()
                .await
                .expect_err("the write is answered by an error");
            assert_eq!(head(&bare), format!("ref: refs/heads/{expected}"));
            db.execute_unprepared(&format!("DROP TRIGGER no_answer_{row}"))
                .await
                .unwrap();
        }
    }

    /// Every push asks, and one with nothing to choose stands in nobody's way.
    #[tokio::test]
    async fn a_push_to_a_repository_with_a_default_branch_waits_for_nobody() {
        use crate::operation_lock::{self, Subject};

        let (temp, db, repo_id) = repository_with_branches("later").await;
        let _rename = operation_lock::take(temp.path(), Subject::Repository(repo_id))
            .await
            .unwrap();
        let adopted = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            super::adopt_unborn_default_branch(&db, temp.path(), repo_id, |_| {
                panic!("there is nothing to choose")
            }),
        )
        .await
        .expect("it waited for the lock of the repository");
        assert_eq!(adopted.unwrap(), None);
    }

    /// card_71f0f67008a8: nobody knew whether the row was written, `HEAD` was put
    /// back, and the row has the new branch after all.
    #[tokio::test]
    async fn head_follows_the_row_once_the_database_answers() {
        use sea_orm::ConnectionTrait as _;

        let (temp, db, repo_id) = repository_with_branches("unanswered").await;
        let bare = temp.path().join("unanswered/site.git");
        assert!(
            rg_db::ops::repo_ops::set_default_branch(&db, repo_id, "dev")
                .await
                .unwrap()
        );
        db.execute_unprepared("ALTER TABLE repositories RENAME TO out_of_order")
            .await
            .unwrap();
        let settling = tokio::spawn(super::settle_head_later(
            db.clone(),
            temp.path().to_path_buf(),
            repo_id,
            [0, 0, 500, 500, 500, 500, 500, 500].map(std::time::Duration::from_millis),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(head(&bare), "ref: refs/heads/main", "nobody knew yet");
        db.execute_unprepared("ALTER TABLE out_of_order RENAME TO repositories")
            .await
            .unwrap();
        settling.await.unwrap();
        assert_eq!(head(&bare), "ref: refs/heads/dev");

        // A branch that is not there is no place for `HEAD`, and none to show.
        let named = async |branch| {
            assert!(
                rg_db::ops::repo_ops::set_default_branch(&db, repo_id, branch)
                    .await
                    .unwrap()
            );
            super::settle_head(&db, temp.path(), repo_id).await.unwrap();
            let row = rg_db::ops::repo_ops::find_by_id(&db, repo_id).await;
            row.unwrap().unwrap().default_branch
        };
        assert_eq!(named("absent").await, "dev");
        assert_eq!(head(&bare), "ref: refs/heads/dev");
        // With no commit at `HEAD` either there is nothing to choose by.
        git(&["symbolic-ref", "HEAD", "refs/heads/unborn"], Some(&bare));
        assert_eq!(named("absent").await, "absent");
        assert_eq!(head(&bare), "ref: refs/heads/unborn");
    }

    /// card_fd1a35f2adae: the pass goes over every repository, an organization's
    /// too, and one that is taken costs the others nothing.
    #[tokio::test]
    async fn a_pass_makes_head_and_the_row_of_every_repository_agree() {
        use crate::operation_lock::{self, Subject};

        let (temp, db, taken) = repository_with_branches("passer").await;
        let root = temp.path();
        let row = async |repo_id| {
            let row = rg_db::ops::repo_ops::find_by_id(&db, repo_id).await;
            row.unwrap().unwrap()
        };
        let owner = row(taken).await.owner_id;
        let organization =
            rg_db::ops::org_ops::create_org(&db, "club", None, None, owner, "public")
                .await
                .unwrap();
        let bare = |address: &str| root.join(format!("{address}.git"));
        let mut others = Vec::new();
        for (name, org_id) in [("second", None), ("third", Some(organization.id))] {
            let repo = super::create_repo(&db, owner, name, None, false, root, org_id)
                .await
                .unwrap();
            let address = format!("{}/{name}", org_id.map_or("passer", |_| "club"));
            std::fs::remove_dir_all(bare(&address)).unwrap();
            let source = bare("passer/site");
            let target = bare(&address);
            git(
                &[
                    "clone",
                    "--bare",
                    source.to_str().unwrap(),
                    target.to_str().unwrap(),
                ],
                None,
            );
            others.push(repo.id);
        }
        for (repo_id, address, at_head, in_row) in [
            (taken, "passer/site", "dev", "main"),
            // The settings were being changed: the row did not follow.
            (others[0], "passer/second", "dev", "main"),
            // A first push: the row names what was never made.
            (others[1], "club/third", "release", "unborn"),
        ] {
            let at_head = format!("refs/heads/{at_head}");
            git(&["symbolic-ref", "HEAD", &at_head], Some(&bare(address)));
            assert!(
                rg_db::ops::repo_ops::set_default_branch(&db, repo_id, in_row)
                    .await
                    .unwrap()
            );
        }

        let rename = operation_lock::take(root, Subject::Repository(taken))
            .await
            .unwrap();
        crate::repo::settle_default_branches(&db, root).await;
        assert_eq!(head(&bare("passer/site")), "ref: refs/heads/dev");
        assert_eq!(head(&bare("passer/second")), "ref: refs/heads/main");
        assert_eq!(row(others[0]).await.default_branch, "main");
        assert_eq!(head(&bare("club/third")), "ref: refs/heads/release");
        assert_eq!(row(others[1]).await.default_branch, "release");

        // Its first push did not get to a default branch.
        let packed = bare("passer/second");
        git(&["pack-refs", "--all"], Some(&packed));
        git(&["branch", "-D", "main"], Some(&bare("club/third")));
        for (repo_id, address) in [(others[0], "passer/second"), (others[1], "club/third")] {
            git(
                &["symbolic-ref", "HEAD", "refs/heads/unborn"],
                Some(&bare(address)),
            );
            assert!(
                rg_db::ops::repo_ops::set_default_branch(&db, repo_id, "unborn")
                    .await
                    .unwrap()
            );
        }
        // A mirror is asked about the one its upstream has.
        let now = chrono::Utc::now();
        let mirror = rg_db::ops::mirror_ops::create(
            &db,
            rg_db::entities::mirror::ActiveModel {
                repo_id: sea_orm::Set(others[0]),
                url: sea_orm::Set("https://upstream.invalid/second.git".into()),
                sync_interval_seconds: sea_orm::Set(3600),
                status: sea_orm::Set(rg_db::entities::mirror::STATUS_ACTIVE.into()),
                created_at: sea_orm::Set(now),
                updated_at: sea_orm::Set(now),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        crate::repo::settle_default_branches(&db, root).await;
        assert_eq!(head(&packed), "ref: refs/heads/unborn");
        let mut mirror: rg_db::entities::mirror::ActiveModel = mirror.into();
        mirror.status = sea_orm::Set(rg_db::entities::mirror::STATUS_INACTIVE.into());
        sea_orm::ActiveModelTrait::update(mirror, &db)
            .await
            .unwrap();
        crate::repo::settle_default_branches(&db, root).await;
        assert_eq!(head(&packed), "ref: refs/heads/main");
        assert_eq!(row(others[0]).await.default_branch, "main");
        assert_eq!(head(&bare("club/third")), "ref: refs/heads/dev");
        assert_eq!(row(others[1]).await.default_branch, "dev");

        drop(rename);
        let settled = row(others[0]).await.updated_at;
        crate::repo::settle_default_branches(&db, root).await;
        assert_eq!(head(&bare("passer/site")), "ref: refs/heads/main");
        assert_eq!(row(others[0]).await.updated_at, settled);
    }

    #[tokio::test]
    async fn adoption_and_settings_serialize_on_sqlite() {
        let temp = tempfile::tempdir().expect("temporary database directory");
        let url = format!(
            "sqlite://{}?mode=rwc",
            temp.path().join("test.db").display()
        );
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 3)
            .await
            .expect("connect SQLite");
        rg_db::run_migrations(&db).await.expect("migrate SQLite");
        adoption_and_settings_with_database(db).await;
    }

    #[tokio::test]
    #[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable database"]
    async fn adoption_and_settings_serialize_on_server_database() {
        let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
            .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 3)
            .await
            .expect("connect server database");
        rg_db::run_migrations(&db)
            .await
            .expect("migrate server database");
        adoption_and_settings_with_database(db).await;
    }
}

/// Apply [`RepoSettingsChange`] to `repo` (card_3625a7b89abb).
///
/// * The default branch has to exist, and it is moved where clients read it —
///   `HEAD` of the bare repository, which is what `git clone` checks out — as
///   well as in the row the UI reads. `HEAD` goes first: a row naming a branch
///   the repository does not point at is the disagreement this function exists
///   to prevent, and on a failed row write `HEAD` is put back.
/// * All of it is written together, with the line about the visibility in the
///   audit log, so a change that is refused has changed nothing.
/// * While the default branch changes, the repository stays where it is, and one
///   that is being moved, deleted or imported into refuses the change as a
///   conflict ([`keep_storage_in_place`]). The repository's lock comes first and
///   [`lock_default_branch`] second, as in a rename.
/// * A visibility change drops the cached access decisions of the repository,
///   so making it private closes anonymous reads on the very next request.
pub async fn update_repo_settings(
    db: &DatabaseConnection,
    repo_root: &std::path::Path,
    repo: &rg_db::entities::repository::Model,
    change: RepoSettingsChange,
) -> Result<rg_db::entities::repository::Model> {
    change.check()?;
    let changes_visibility = change
        .is_private
        .is_some_and(|private| private != repo.is_private);
    let repo_id = repo.id;
    // A task of its own: whoever asked may be gone while the database is waited
    // for, and `HEAD` has to be put back all the same.
    let write = {
        let (db, repo_root) = (db.clone(), repo_root.to_path_buf());
        async move {
            let branch = change.default_branch.clone();
            let write = |branch| {
                let (db, settings) = (&db, change.in_the_row(branch));
                async move {
                    if settings.is_empty() {
                        return Ok(Some(()));
                    }
                    let answer = repo_ops::update_settings(db, repo_id, &settings).await;
                    let written = settings_written(db, repo_id, &settings, answer).await?;
                    Ok(written.then_some(()))
                }
            };
            if branch.is_none() {
                return write(None)
                    .await?
                    .ok_or_else(|| crate::error::not_found("repository"));
            }
            let place = keep_storage_in_place(&db, &repo_root, repo_id).await?;
            let repo_path = repo_root.join(format!("{}/{}.git", place.owner, place.name));
            let written = write_with_default_branch(&db, repo_id, &repo_path, branch, write).await;
            if let Err(error) = &written {
                // The row was asked and did not answer either. `HEAD` was put back,
                // and the row may say something else.
                if error.is::<rg_db::CommitOutcomeUnknown>() {
                    let delays = HEAD_SETTLING_DELAYS_SECS.map(std::time::Duration::from_secs);
                    tokio::spawn(settle_head_later(db.clone(), repo_root, repo_id, delays));
                }
            }
            written
        }
    };
    let written = tokio::spawn(write)
        .await
        .context("repository settings task failed")?;
    // After an error too: it may have come from a `COMMIT` that went through.
    if changes_visibility {
        invalidate_perm_cache_repo(db, repo_id);
    }
    written?;

    repo_ops::find_by_id(db, repo_id)
        .await?
        .ok_or_else(|| crate::error::not_found("repository"))
}

/// What `answer`, the one to writing `settings`, says about the row. `HEAD` is put
/// back after an error, so one that comes from the `COMMIT` is followed by the
/// question which default branch the row names now: whoever holds the lock on it
/// is the only one to have changed it.
async fn settings_written(
    db: &DatabaseConnection,
    repo_id: i64,
    settings: &repo_ops::SettingsUpdate,
    answer: Result<bool>,
) -> Result<bool> {
    let Some(branch) = settings.default_branch.as_deref() else {
        return answer;
    };
    match answer {
        Err(error) if error.is::<rg_db::CommitOutcomeUnknown>() => {
            match row_after_error(db, repo_id, &error).await {
                Some(row) if row.deleted_at.is_none() && row.default_branch == branch => Ok(true),
                _ => Err(error),
            }
        }
        answered => answered,
    }
}

/// The longest description a repository may carry.
pub const MAX_REPO_DESCRIPTION_CHARS: usize = 2000;

/// Rename a repository inside its namespace (card_3625a7b89abb).
///
/// A rename is a transfer to the same namespace under another name: every
/// storage family keyed by `<owner>/<repo>` — the Git directory, the LFS,
/// release and package blob prefixes, the OCI namespace, the legacy
/// directories — moves through the very same journaled, crash-recoverable
/// path a transfer takes, and the repository row keeps its id, so issues, pull
/// requests, stars and every id-keyed row stay attached. Who may rename is the
/// route's question (repository administrators); this function does not ask
/// it again. `audit` is its line in the audit log, as for [`transfer_repo`].
/// It is about repository `repo_id`, as long as that is at `owner/repo_name`.
///
/// `settings` are what the same request changes besides the name: they are
/// changed with it, or nothing is.
#[allow(
    clippy::too_many_arguments,
    reason = "the same explicit storage domains a transfer receives, so a rename cannot move only one of them"
)]
pub async fn rename_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    owner: &str,
    repo_name: &str,
    new_name: &str,
    settings: RepoSettingsChange,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    audit: &AuditEvent,
) -> Result<rg_db::entities::repository::Model> {
    crate::validate_repo_name(new_name)?;
    settings.check()?;
    // Compared with the row's spelling, not the request's: on MySQL's default
    // collation `alice/myrepo` reaches `Alice/MyRepo`, and a request to call it
    // `myrepo` is a rename, not a no-op (card_3f1936e7d4a7).
    let repo = repo_ops::find_by_id(db, repo_id)
        .await?
        .filter(|repo| repo.deleted_at.is_none())
        .ok_or_else(|| crate::error::not_found("repository"))?;
    if new_name == repo.name {
        // Called that already, by this request or by another. What is left are the
        // settings, and those are the repository's wherever it is.
        return update_repo_settings(db, repo_root, &repo, settings).await;
    }
    rebind_repository_with_after_commit(
        db,
        repo_id,
        None,
        owner,
        repo_name,
        owner,
        Some(new_name),
        &settings,
        repo_root,
        blob_storage,
        oci_storage,
        audit,
        None,
        || async {},
    )
    .await
}

/// Where a move that takes along what people leave puts what it took. It is written
/// before the commit, so it holds even where the commit did not answer.
type Taken = std::sync::Mutex<Vec<crate::left_access::Left>>;

/// Move a repository to `new_owner/new_repo_name` — a transfer, a rename, or
/// both. `required_owner` is the account that alone may do it, when the
/// caller has not already decided that (a transfer: only the owner gives a
/// repository away). `new_repo_name` is `None` when the name stays.
///
/// `repo_id` is not found any more when it is not at `owner/repo_name`, whoever
/// is there now: it was asked for where it was. Every path, key and journal entry
/// below is built from the names its rows spell: on MySQL's
/// default collation `alice/myrepo` finds `Alice/MyRepo`, and storage sits
/// under the second spelling only (card_3f1936e7d4a7).
#[allow(clippy::too_many_arguments)]
async fn rebind_repository_with_after_commit<F, Fut>(
    db: &DatabaseConnection,
    repo_id: i64,
    required_owner: Option<i64>,
    owner: &str,
    repo_name: &str,
    new_owner: &str,
    new_repo_name: Option<&str>,
    settings: &RepoSettingsChange,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    audit: &AuditEvent,
    taken: Option<&Taken>,
    after_commit: F,
) -> Result<rg_db::entities::repository::Model>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let repo = repo_ops::find_by_id(db, repo_id)
        .await?
        .filter(|repo| repo.deleted_at.is_none())
        .ok_or_else(|| crate::error::not_found("repository"))?;
    let lock = match operation_lock::take(repo_root, Subject::Repository(repo.id)).await {
        Ok(lock) => lock,
        Err(error) => return Err(naming_the_import(db, &repo, error).await),
    };
    lock.scope(rebind_locked_repository(
        db,
        repo.id,
        required_owner,
        owner,
        repo_name,
        new_owner,
        new_repo_name,
        settings,
        repo_root,
        blob_storage,
        oci_storage,
        audit,
        taken,
        after_commit,
    ))
    .await
}

#[allow(
    clippy::too_many_arguments,
    reason = "what rebind_repository_with_after_commit takes, plus the repository it locked"
)]
async fn rebind_locked_repository<F, Fut>(
    db: &DatabaseConnection,
    locked_id: i64,
    required_owner: Option<i64>,
    owner: &str,
    repo_name: &str,
    new_owner: &str,
    new_repo_name: Option<&str>,
    settings: &RepoSettingsChange,
    repo_root: &std::path::Path,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    audit: &AuditEvent,
    taken: Option<&Taken>,
    after_commit: F,
) -> Result<rg_db::entities::repository::Model>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    deletion_recovery::settle_before(repo_root, blob_storage, db, locked_id).await?;

    // Looked up again: a move that held the lock until now may have taken the
    // repository away from this address.
    let (repo, owner) = find_repo_and_namespace_by_owner_name(db, owner, repo_name)
        .await?
        .filter(|(repo, _)| repo.id == locked_id)
        .ok_or_else(|| crate::error::not_found("repository"))?;
    let owner = owner.as_str();
    let repo_name = repo.name.clone();
    let repo_name = repo_name.as_str();
    let new_repo_name = new_repo_name.unwrap_or(repo_name);

    // The personal namespace's rule is the row's own: `owner_id`, nobody else.
    // An organization repository's rule is its membership's `owner` role,
    // decided by the route's `RepoOwner` gate (`can_own_repo`) and not
    // re-derived here from a column that does not grant it.
    if required_owner.is_some_and(|user_id| repo.org_id.is_none() && repo.owner_id != user_id) {
        return Err(crate::error::forbidden(
            "only the repository owner can transfer it",
        ));
    }

    let (new_owner_id, new_org_id, new_owner_name) = resolve_owner(db, new_owner).await?;

    ensure_repo_name_free(
        db,
        new_owner_id,
        new_org_id,
        new_repo_name,
        // A transfer moves this row; it is not a second repository of that name.
        Some(repo.id),
        &format!("repository '{new_repo_name}' already exists at destination"),
    )
    .await?;

    // Build every BlobKey before moving Git — and before taking the lease below.
    // A malformed historical namespace must fail as one untouched transfer that
    // never claimed anything, not after the repository directory has already left
    // its owner.
    let blob_prefixes =
        repository_transfer_blob_prefixes(owner, &new_owner_name, repo_name, new_repo_name)?;
    let old_path = repo_root.join(format!("{}/{}.git", owner, repo_name));
    let new_path = repo_root.join(format!("{}/{}.git", new_owner_name, new_repo_name));

    // From here to the ownership commit the bytes and the row disagree about
    // which namespace they are in, and the deletion of the source account or
    // organization walks exactly that row. The lease is what tells it so: see
    // `repo_ops::bid_for_transfer_lease` and the migration that created the
    // table. It also verifies, under the same lock a retirement claim contends
    // for, that the source namespace is still open — so a claim that already
    // landed refuses this transfer before a single byte moves.
    let lease_token = deletion_recovery::new_move_id(repo.id);
    let bid = rg_db::contention::retry_transaction("bid for a repository transfer lease", || {
        repo_ops::bid_for_transfer_lease(
            db,
            repo.id,
            repo.owner_id,
            repo.org_id,
            owner,
            &new_owner_name,
            &lease_token,
            chrono::Utc::now() - repo_ops::TRANSFER_LEASE_STALE_AFTER,
        )
    })
    .await?;
    match bid {
        repo_ops::TransferLeaseBid::Granted | repo_ops::TransferLeaseBid::TakenOver => {}
        repo_ops::TransferLeaseBid::Busy => {
            return Err(crate::error::conflict(format!(
                "repository '{repo_name}' is already being transferred; wait for that transfer to \
                 finish before starting another"
            )));
        }
        repo_ops::TransferLeaseBid::SourceAccountClosed => {
            return Err(crate::error::conflict(format!(
                "the account owning '{owner}' is being deleted; repository '{repo_name}' cannot be \
                 transferred out of it"
            )));
        }
        repo_ops::TransferLeaseBid::SourceOrganizationClosed => {
            return Err(crate::error::conflict(format!(
                "organization '{owner}' is being deleted; repository '{repo_name}' cannot be \
                 transferred out of it"
            )));
        }
        repo_ops::TransferLeaseBid::RepositoryGone => {
            return Err(crate::error::not_found("repository"));
        }
    }

    // `HEAD` moves first and at the old place, where it is put back when the
    // move has been taken back.
    let branch = settings.default_branch.clone();
    let moved = write_with_default_branch(db, repo.id, &old_path, branch, |branch| {
        let settings = settings.in_the_row(branch);
        let (repo, new_owner_name, lease_token) = (&repo, &new_owner_name, &lease_token);
        let (old_path, new_path) = (&old_path, &new_path);
        async move {
            move_repository_storage_and_commit(
                db,
                repo,
                owner,
                repo_name,
                new_owner_id,
                new_org_id,
                new_owner_name,
                new_repo_name,
                &settings,
                blob_prefixes,
                blob_storage,
                oci_storage,
                audit,
                taken,
                repo_root,
                old_path,
                new_path,
                lease_token,
            )
            .await
            .map(Some)
        }
    })
    .await;

    // A move that could not take everything back, or does not know whether it
    // had to, keeps its lease along with its journal entry: the next operation
    // has to wait until recovery is done.
    if let Err(error) = &moved {
        if deletion_recovery::left_bytes_behind(error) {
            return moved;
        }
    }

    // Released before `after_commit` runs and before the caller is answered,
    // whichever way the move went: a lease outliving its transfer would make the
    // repository untransferable and its namespace undeletable until it went
    // stale. `false` means this transfer had already been timed out — it is not
    // an error here, but it is the one thing an operator would want to see.
    match repo_ops::release_transfer_lease(db, repo.id, &lease_token).await {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            repo_id = repo.id,
            "the repository transfer lease was taken over while this transfer was moving storage"
        ),
        Err(error) => tracing::warn!(
            repo_id = repo.id,
            error = %format!("{error:#}"),
            "the repository transfer lease could not be released; it will be reclaimed once stale"
        ),
    }

    let moved = moved?;
    after_commit().await;
    // Ownership (and thus who can read/write) changed — drop cached decisions.
    invalidate_perm_cache_repo(db, repo.id);
    Ok(moved)
}

/// Move every storage namespace of a repository and commit its new owner.
///
/// Split out of [`transfer_repo_with_after_commit`] so the transfer lease has
/// exactly one acquire and one release around the whole mutating span, however
/// this returns. Every failure path restores the namespaces it had already
/// moved, in reverse order — and this layer is what makes that true for the
/// failure no process can compensate for: its own death.
///
/// The renames below are reversible only by a process that lives to reverse
/// them, and a `SIGKILL` between the last of them and `transfer_owner` leaves
/// the row naming the old owner while every byte sits under the new one. Half
/// the storage families build their keys from the `<owner>/<repo>` pair at read
/// time, so that repository stops finding its own LFS objects, packages and
/// layers with a database that is perfectly intact — and `<old>/<repo>.git` is
/// not there for `git clone` either. The journal entry opened here, and the
/// marker written the moment the ownership row commits, are what let the next
/// process finish the move in whichever direction it was actually going.
#[allow(clippy::too_many_arguments)]
async fn move_repository_storage_and_commit(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    owner: &str,
    repo_name: &str,
    new_owner_id: i64,
    new_org_id: Option<i64>,
    new_owner_name: &str,
    new_repo_name: &str,
    settings: &repo_ops::SettingsUpdate,
    blob_prefixes: Vec<TransferredBlobPrefix>,
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    audit: &AuditEvent,
    taken: Option<&Taken>,
    repo_root: &std::path::Path,
    old_path: &std::path::Path,
    new_path: &std::path::Path,
    transfer_id: &str,
) -> Result<rg_db::entities::repository::Model> {
    // New backend-neutral keys replaced the two paths below, but installations
    // that predate that migration can still read these directories. They are
    // just as namespace-bound as their blob counterparts and must move too.
    let legacy_paths = [
        (
            crate::lfs::service::lfs_root(repo_root, owner, repo_name),
            crate::lfs::service::lfs_root(repo_root, new_owner_name, new_repo_name),
            "legacy LFS directory",
        ),
        (
            crate::release::service::legacy_asset_root(repo_root, owner, repo_name),
            crate::release::service::legacy_asset_root(repo_root, new_owner_name, new_repo_name),
            "legacy release asset directory",
        ),
    ];

    // Everything above only *named* things; nothing has moved yet, which is
    // what makes this the last moment a complete entry can be written. It goes
    // under the token of the lease, which is how a startup pass finds the lease
    // of a move that is over.
    let mut journal_entry = vec![deletion_recovery::StagedBytes::path(old_path, new_path)?];
    journal_entry.extend(blob_prefixes.iter().map(|prefix| {
        deletion_recovery::StagedBytes::blob_prefix(&prefix.source, &prefix.destination)
    }));
    for (source, destination, _) in &legacy_paths {
        journal_entry.push(deletion_recovery::StagedBytes::path(source, destination)?);
    }
    journal_entry.extend(oci_storage.planned_repository_transfer_journal(
        owner,
        repo_name,
        new_owner_name,
        new_repo_name,
    )?);
    deletion_recovery::open_repository_move(blob_storage, transfer_id, repo.id, journal_entry)
        .await?;

    let outcome = move_journaled_repository_storage_and_commit(
        db,
        repo,
        owner,
        repo_name,
        new_owner_id,
        new_org_id,
        new_owner_name,
        new_repo_name,
        settings,
        blob_prefixes,
        legacy_paths,
        blob_storage,
        oci_storage,
        audit,
        taken,
        old_path,
        new_path,
        transfer_id,
    )
    .await;

    // The entry has done its job once the bytes are where the row says: at the
    // destination after a success, back under the source after a refusal.
    // Dropping it keeps a later pass from re-deciding a move that is over. Bytes
    // that could not be put back are what it still has to say.
    if !outcome
        .as_ref()
        .is_err_and(deletion_recovery::left_bytes_behind)
    {
        deletion_recovery::close(blob_storage, transfer_id).await;
    }
    outcome
}

/// The transfer's mutating span, with its journal entry already open.
#[allow(clippy::too_many_arguments)]
async fn move_journaled_repository_storage_and_commit(
    db: &DatabaseConnection,
    repo: &rg_db::entities::repository::Model,
    owner: &str,
    repo_name: &str,
    new_owner_id: i64,
    new_org_id: Option<i64>,
    new_owner_name: &str,
    new_repo_name: &str,
    settings: &repo_ops::SettingsUpdate,
    blob_prefixes: Vec<TransferredBlobPrefix>,
    legacy_paths: [(std::path::PathBuf, std::path::PathBuf, &'static str); 2],
    blob_storage: &dyn BlobStorage,
    oci_storage: &crate::package_registry::oci::storage::OciStorage,
    audit: &AuditEvent,
    taken: Option<&Taken>,
    old_path: &std::path::Path,
    new_path: &std::path::Path,
    transfer_id: &str,
) -> Result<rg_db::entities::repository::Model> {
    // The rows follow the bytes, so both use the prefixes the bytes move by. A
    // name that makes no key is refused here, before anything has moved.
    let key_prefix = |kind: &str, namespace: &str, name: &str| -> Result<String> {
        Ok(format!(
            "{}/",
            BlobKey::from_segments([kind, namespace, name])?
        ))
    };
    let package_source = key_prefix("packages", owner, repo_name)?;
    let package_destination = key_prefix("packages", new_owner_name, new_repo_name)?;
    let oci_source = key_prefix("oci", owner, repo_name)?;
    let oci_destination = key_prefix("oci", new_owner_name, new_repo_name)?;

    std::fs::create_dir_all(
        new_path
            .parent()
            .context("new path has no parent directory")?,
    )
    .with_context(|| format!("failed to create directory: {:?}", new_path.parent()))?;
    match directory_name::rename_to_free_name(old_path, new_path) {
        Ok(()) => {}
        // A repository that is being created there has no row yet.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(crate::error::conflict(format!(
                "repository storage for '{new_owner_name}/{new_repo_name}' is already occupied"
            )));
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("failed to move repository from {old_path:?} to {new_path:?}")
            });
        }
    }

    let mut moved = MovedRepositoryStorage {
        old_path,
        new_path,
        blobs: Vec::new(),
        directories: Vec::new(),
        oci: None,
    };
    match transfer_blob_prefixes(blob_storage, blob_prefixes, repo.id).await {
        Ok(blobs) => moved.blobs = blobs,
        Err(error) => {
            return Err(moved
                .put_back(blob_storage, oci_storage, repo.id, error)
                .await);
        }
    }

    for (source, destination, kind) in legacy_paths {
        match transfer_optional_repository_directory(source, destination, kind) {
            Ok(Some(directory)) => moved.directories.push(directory),
            Ok(None) => {}
            Err(error) => {
                return Err(moved
                    .put_back(blob_storage, oci_storage, repo.id, error)
                    .await);
            }
        }
    }

    match oci_storage
        .transfer_repository(owner, repo_name, new_owner_name, new_repo_name)
        .await
    {
        Ok(oci) => moved.oci = Some(oci),
        Err(error) => {
            return Err(moved
                .put_back(blob_storage, oci_storage, repo.id, error)
                .await);
        }
    }

    // Retried, because giving up here means moving every byte back. Transactions
    // agree on the order of their locks (`rg_db`'s `namespace_locks`), but on a
    // server the database takes locks of its own for foreign keys and index
    // gaps, and may still end this transaction in favour of another one.
    let taking = taken.map(|taken| crate::left_access::TakenByTransfer {
        namespace: new_owner_name,
        repo,
        audit,
        taken,
    });
    let taking = taking
        .as_ref()
        .map(|taking| taking as &dyn repo_ops::WithTransfer);
    let audit = audit.entry();
    let transfer = rg_db::contention::retry_transaction("transfer a repository", || {
        repo_ops::transfer_owner(
            db,
            repo.id,
            new_owner_id,
            new_org_id,
            repo.owner_id,
            repo.org_id,
            owner,
            new_owner_name,
            repo_name,
            new_repo_name,
            repo_ops::MovedKeyPrefix {
                source: &package_source,
                destination: &package_destination,
            },
            repo_ops::MovedKeyPrefix {
                source: &oci_source,
                destination: &oci_destination,
            },
            settings,
            Some(&audit),
            taking,
        )
    })
    .await;
    // An error leaves open whether the row was changed, so the row says it.
    let transfer = match transfer {
        Err(error) => match row_after_error(db, repo.id, &error).await {
            Some(row) if is_address_of(&row, repo.owner_id, repo.org_id, repo_name) => Err(error),
            Some(row) if is_address_of(&row, new_owner_id, new_org_id, new_repo_name) => {
                Ok(repo_ops::TransferOwnerOutcome::Transferred(row))
            }
            _ => return Err(deletion_recovery::undecided(&error)),
        },
        answered => answered,
    };
    // Every refusal below has already had its ownership update rolled back, so
    // the only thing left is to return the storage to the source.
    let refusal = match transfer {
        Ok(repo_ops::TransferOwnerOutcome::Transferred(transferred)) => {
            // The row now names the destination, so every byte moved above is
            // exactly where it belongs. Without this marker a startup pass that
            // found this entry would read it as a transfer that never committed
            // and move the whole repository back under its previous owner.
            if let Err(error) = deletion_recovery::mark_committed(blob_storage, transfer_id).await {
                tracing::warn!(
                    repo_id = repo.id,
                    error = %format!("{error:#}"),
                    "the repository transfer committed, but it could not be marked committed"
                );
            }
            return Ok(transferred);
        }
        Ok(repo_ops::TransferOwnerOutcome::DestinationAccountClosed) => {
            crate::error::conflict(format!(
                "the account owning '{new_owner_name}' is being deleted; repository \
                 '{repo_name}' was moved back to its previous owner"
            ))
        }
        Ok(repo_ops::TransferOwnerOutcome::DestinationOrganizationClosed) => {
            crate::error::conflict(format!(
                "organization '{new_owner_name}' is being deleted; repository '{repo_name}' was \
                 moved back to its previous owner"
            ))
        }
        // The lease this transfer holds keeps the source's deleter out of
        // `delete_repo` entirely, so reaching here means the retirement claim
        // landed after the lease was taken: the deleter has refused and backed
        // off, and this transfer must not commit into a namespace whose storage
        // somebody is about to collect (card_507ff03ec043).
        Ok(repo_ops::TransferOwnerOutcome::SourceAccountClosed) => crate::error::conflict(format!(
            "the account owning '{owner}' is being deleted; repository '{repo_name}' was left \
                 with its previous owner"
        )),
        Ok(repo_ops::TransferOwnerOutcome::SourceOrganizationClosed) => {
            crate::error::conflict(format!(
                "organization '{owner}' is being deleted; repository '{repo_name}' was left with \
                 its previous owner"
            ))
        }
        Err(error) => {
            // Same race as the create paths, one statement later: the free-name
            // check above passed, and someone else claimed the destination name
            // before this update landed. That is the caller's answer in the
            // words that check uses, not a server fault.
            if rg_db::is_unique_violation_anyhow(&error) {
                crate::error::conflict(format!(
                    "repository '{new_repo_name}' already exists at destination"
                ))
            } else {
                error
            }
        }
    };
    Err(moved
        .put_back(blob_storage, oci_storage, repo.id, refusal)
        .await)
}

/// Whether the live repository `row` is called `name` in the namespace of
/// `org_id`, or of `owner_id` when it is a personal one.
fn is_address_of(
    row: &rg_db::entities::repository::Model,
    owner_id: i64,
    org_id: Option<i64>,
    name: &str,
) -> bool {
    row.deleted_at.is_none()
        && row.name == name
        && row.org_id == org_id
        && (org_id.is_some() || row.owner_id == owner_id)
}

/// What a move has taken to the destination so far.
struct MovedRepositoryStorage<'a> {
    old_path: &'a std::path::Path,
    new_path: &'a std::path::Path,
    blobs: Vec<TransferredBlobPrefix>,
    directories: Vec<TransferredRepositoryDirectory>,
    oci: Option<crate::package_registry::oci::storage::TransferredOciRepository>,
}

impl MovedRepositoryStorage<'_> {
    /// Return every namespace to the source in the reverse order it left, and
    /// say in `error` when that did not work for all of them.
    async fn put_back(
        self,
        blob_storage: &dyn BlobStorage,
        oci_storage: &crate::package_registry::oci::storage::OciStorage,
        repo_id: i64,
        error: anyhow::Error,
    ) -> anyhow::Error {
        let mut restored = true;
        if let Some(oci) = self.oci {
            restored &= oci_storage.restore_repository_transfer(oci).await;
        }
        restored &= restore_transferred_repository_directories(&self.directories, repo_id);
        restored &= restore_transferred_blob_prefixes(blob_storage, &self.blobs, repo_id).await;
        restored &= restore_transferred_repository_directory(self.new_path, self.old_path, repo_id);
        if restored {
            return error;
        }
        // Some refusals say that the repository was moved back, and that is not
        // what happened.
        deletion_recovery::unless_restored(false, anyhow::anyhow!("{error:#}"))
    }
}

// ── Commit Status ──────────────────────────────────────────────────────

/// Create a commit status. Validates that state is one of: pending, success, failure, error.
///
/// A status can be the one a merge into a protected branch waits for
/// (`branch_protection::service::check_merge_allowed`): the caller has checked
/// that whoever reports it may write to the repository, and tells the merges
/// waiting on `sha` about a green one.
// Wide by design: mirrors the commit_status column set.
#[allow(clippy::too_many_arguments)]
pub async fn create_commit_status(
    db: &DatabaseConnection,
    repo_id: i64,
    sha: &str,
    state: &str,
    context: &str,
    description: Option<&str>,
    target_url: Option<&str>,
    creator_id: i64,
) -> Result<rg_db::entities::commit_status::Model> {
    let valid_states = ["pending", "success", "failure", "error"];
    if !valid_states.contains(&state) {
        return Err(crate::error::invalid_request(format!(
            "invalid commit status state: '{state}', must be one of: {valid_states:?}"
        )));
    }
    // Every one of these lands in a bounded column — `sha` in `VARCHAR(40)`,
    // `context` in `VARCHAR(255)`, the other two in `VARCHAR(500)` — and the
    // bound holds on PostgreSQL and MySQL alike. Unchecked, a longer value was
    // the database refusing the insert, so a CI integration posting a long
    // description was told the server had failed (card_51b860efc19c).
    if !(sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())) {
        return Err(crate::error::invalid_request(
            "sha must be a full 40-character commit id",
        ));
    }
    // A pull request names its head in lower case.
    let sha = &sha.to_ascii_lowercase();
    use crate::text_limits::{check, check_optional, MAX_LINE_CHARS, MAX_STATUS_TEXT_CHARS};
    check("context", context, MAX_LINE_CHARS)?;
    crate::check_name::validate("context", context)?;
    check_optional("description", description, MAX_STATUS_TEXT_CHARS)?;
    check_optional("target_url", target_url, MAX_STATUS_TEXT_CHARS)?;
    let target_url = commit_status_target_url(target_url)?;
    crate::auth::credential_context::refuse_required_status(db, repo_id, context).await?;

    let now = Utc::now();
    let model = rg_db::entities::commit_status::ActiveModel {
        repo_id: sea_orm::Set(repo_id),
        sha: sea_orm::Set(sha.to_string()),
        state: sea_orm::Set(state.to_string()),
        context: sea_orm::Set(context.to_string()),
        description: sea_orm::Set(description.map(str::to_string)),
        target_url: sea_orm::Set(target_url.map(str::to_string)),
        creator_id: sea_orm::Set(Some(creator_id)),
        created_at: sea_orm::Set(now),
        updated_at: sea_orm::Set(now),
        ..Default::default()
    };

    rg_db::ops::commit_status_ops::create_or_update(db, repo_id, sha, context, model)
        .await?
        .ok_or_else(|| crate::error::not_found("repository"))
}

/// The link a commit status offers, if any: an absolute `http(s)` URL.
///
/// The UI renders it as `<a href>` beside every commit, and whoever can post a
/// status — a CI token, an external webhook — chose it. A `javascript:` link
/// stored as-is was one click from running in the viewer's session, held back
/// only by the CSP (card_36b620ab3467). A blank value is no link at all.
fn commit_status_target_url(target_url: Option<&str>) -> Result<Option<&str>> {
    let Some(raw) = target_url.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    let usable = reqwest::Url::parse(raw)
        .ok()
        .is_some_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some());
    if !usable {
        return Err(crate::error::invalid_request(
            "target_url must be an absolute http(s) URL",
        ));
    }
    Ok(Some(raw))
}

/// List all statuses for a commit SHA in a repository.
pub async fn list_commit_statuses(
    db: &DatabaseConnection,
    repo_id: i64,
    sha: &str,
) -> Result<Vec<rg_db::entities::commit_status::Model>> {
    rg_db::ops::commit_status_ops::list_by_sha(db, repo_id, &sha.to_ascii_lowercase()).await
}

/// Get the combined status for a commit SHA.
/// Returns "failure" if any failure, "pending" if any pending, "success" otherwise.
pub async fn get_combined_status(
    db: &DatabaseConnection,
    repo_id: i64,
    sha: &str,
) -> Result<serde_json::Value> {
    let sha = &sha.to_ascii_lowercase();
    let counts = rg_db::ops::commit_status_ops::get_combined_status(db, repo_id, sha).await?;
    let total: i64 = counts.iter().map(|(_, c)| c).sum();

    if total == 0 {
        return Ok(serde_json::json!({
            "state": "pending",
            "sha": sha,
            "total_count": 0,
            "statuses": []
        }));
    }

    let state_map: std::collections::HashMap<&str, i64> =
        counts.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let combined = if state_map.get("failure").is_some_and(|&c| c > 0)
        || state_map.get("error").is_some_and(|&c| c > 0)
    {
        "failure"
    } else if state_map.get("pending").is_some_and(|&c| c > 0) {
        "pending"
    } else {
        "success"
    };

    let statuses = rg_db::ops::commit_status_ops::list_by_sha(db, repo_id, sha).await?;

    Ok(serde_json::json!({
        "state": combined,
        "sha": sha,
        "total_count": total,
        "statuses": statuses
    }))
}

// ── Watch Notifications ────────────────────────────────────────────────

/// Notify watchers of a push event to a repository.
///
/// Called from [`crate::push_hooks::post_push_hooks`], so every transport that
/// runs the post-push hooks fans out to watchers. `pusher_name` is empty when
/// the transport authenticated nobody (open-access server): the body then omits
/// the actor instead of rendering a leading blank, and no recipient is excluded.
///
/// Detached onto `tracker` rather than awaited: the hook run is itself a tracked
/// background task, and one repository's subscriber walk has no business
/// delaying the CI trigger of the next ref in the same push.
pub fn notify_watchers_push(
    db: &impl crate::db::DbPools,
    tracker: &crate::task_tracker::TaskTracker,
    repo_id: i64,
    repo_name: &str,
    pusher_name: &str,
    ref_name: &str,
) {
    let body = if pusher_name.is_empty() {
        format!("New push to {}", ref_name)
    } else {
        format!("{} pushed to {}", pusher_name, ref_name)
    };
    crate::notification::spawn_notify_watchers(
        db,
        tracker,
        crate::notification::WatchEvent {
            repo_id,
            author_name: pusher_name.to_string(),
            title: format!("New push to {}", repo_name),
            notification_type: "push".to_string(),
            body: Some(body),
        },
    );
}

/// The exact ref transition produced by one successful Contents edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEditOutcome {
    pub previous_head_sha: Option<String>,
    pub commit_sha: String,
}

/// Create or update a file in a repository.
///
/// This function:
/// 1. Creates a temp working directory
/// 2. Clones the bare repo
/// 3. Creates/updates the file
/// 4. Commits the change
/// 5. Pushes back to the bare repo
/// 6. Cleans up the temp directory
///
/// - `file_path`: Path within the repo (e.g., "README.md" or "docs/api.md")
/// - `content`: File content (UTF-8 string)
/// - `message`: Commit message
/// - `branch`: Target branch
/// - `new_branch_from`: The branch, tag or commit a new `branch` starts from, read
///   as `?ref=` of the page the author was looking at is, so that it starts from
///   what they saw. Without it the branch has to exist, except in a repository
///   with none.
/// - `sha`: Blob SHA of the file being updated (required for updates to prevent overwrites)
// Wide by design: threads the full write-a-commit context (repo identity, path, content, author).
#[allow(clippy::too_many_arguments)]
pub async fn create_or_update_file(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
    owner: &str,
    repo_name: &str,
    file_path: &str,
    content: &str,
    message: &str,
    branch: &str,
    new_branch_from: Option<&str>,
    sha: Option<&str>,
    author_name: &str,
    author_email: &str,
    repo_root: &std::path::Path,
) -> Result<FileEditOutcome> {
    validate_repo_file_path(file_path)?;
    validate_edit_branch(branch)?;
    validate_commit_message(message)?;
    if content.len() as u64 > MAX_BLOB_API_BYTES {
        return Err(crate::error::payload_too_large(format!(
            "file content exceeds the {MAX_BLOB_API_BYTES}-byte limit"
        )));
    }
    let push_policy = ServerSideCommitPolicy::load(db, repo_id, branch, actor_id).await?;
    // Before the branch can name them: a file that is an LFS pointer needs its
    // object from the moment it is published (card_a4d189b0974c).
    let held = crate::lfs::hold::ObjectHold::of_written_files(db, repo_id, &[content]).await?;
    let repo_path = repo_root.join(format!("{}/{}.git", owner, repo_name));
    let repo_name = repo_name.to_string();
    let file_path = file_path.to_string();
    let content = content.to_string();
    let message = message.to_string();
    let branch = branch.to_string();
    let new_branch_from = new_branch_from.map(str::to_string);
    let expected_sha = sha.map(str::to_string);
    let author_name = author_name.to_string();
    let author_email = author_email.to_string();

    let written_to = repo_path.clone();
    let edit = crate::blocking::change_repository("editing a repository file", move || {
        // The repository row exists (the handler resolved it) but its bare tree
        // does not: a broken `repo_root`, not a broken request. Untyped on
        // purpose, so it stays a 5xx and the path reaches the operator log only.
        if !repo_path.exists() {
            bail!("repository path not found: {:?}", repo_path);
        }
        // Only now that the objects are kept: what the start alone needed would go
        // with the ref that names it.
        let new_branch_from = new_branch_from
            .map(|from| new_branch_start(&repo_path, &from))
            .transpose()?;
        let previous_head_sha = try_get_branch_sha(&repo_path, &branch)?;
        // The commit the edit is made on top of. For a branch the edit creates
        // it is the one the author was looking at, and so the tree the file is
        // checked against, too: creating a file the new branch would already
        // carry is an overwrite, and the `sha` of a file being updated is the
        // one it has there.
        let start = match (&previous_head_sha, new_branch_from) {
            (Some(_), Some(_)) => {
                return Err(crate::error::conflict(format!(
                    "branch '{branch}' already exists: leave out what it starts from to commit \
                     to it, or choose another name"
                )));
            }
            (Some(head), None) => Some(head.clone()),
            (None, from) => {
                refuse_ambiguous_new_branch(&repo_path, &branch)?;
                if from.is_none() && repository_has_branches(&repo_path)? {
                    return Err(crate::error::conflict(format!(
                        "branch '{branch}' does not exist; to create it, say in `from` what \
                         branch, tag or commit it starts from"
                    )));
                }
                from
            }
        };
        let entry = match &start {
            Some(commit) => read_path_entry(&repo_path, commit, &file_path)?,
            None => None,
        };

        // Verify the file SHA if this is an update (not a create).
        if let Some(expected_sha) = expected_sha.as_deref() {
            match entry {
                None | Some(PathEntry::Beneath(_)) => return Err(crate::error::not_found("file")),
                Some(PathEntry::NotAFile(what)) => return Err(not_a_file(what)),
                Some(PathEntry::File(current) | PathEntry::Link(current))
                    if current != expected_sha =>
                {
                    return Err(crate::error::conflict(format!(
                        "file SHA mismatch: expected {expected_sha}, got {current}"
                    )));
                }
                Some(PathEntry::Link(_)) => return Err(not_a_file("a symbolic link")),
                Some(PathEntry::File(_)) => {}
            }
        } else {
            match entry {
                None => {}
                Some(PathEntry::NotAFile(what)) => return Err(not_a_file(what)),
                Some(PathEntry::Beneath(what)) => {
                    return Err(crate::error::invalid_request(format!(
                        "a parent folder of the path is {what}, so no file can be created there"
                    )));
                }
                Some(PathEntry::File(_) | PathEntry::Link(_)) => {
                    return Err(crate::error::conflict(format!(
                        "file already exists: {file_path} (use update with sha)"
                    )));
                }
            }
        }

        let tmp = StagedWorktree::new(
            "file-edit working tree",
            &repo_path,
            crate::staging::WorktreePurpose::FileEdit,
        )?;
        let tmp_path = tmp.path();

        let gateway = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .map_err(|e| anyhow::anyhow!("git CLI not available: {e}"))?;
        prepare_edit_worktree(gateway, &repo_path, tmp_path, start.as_deref())?;
        write_and_stage(gateway, tmp_path, &file_path, &content)?;
        let commit_sha = commit_staged(gateway, tmp_path, &message, &author_name, &author_email)?;
        push_policy.verify_created_commit(tmp_path, previous_head_sha.as_deref(), &commit_sha)?;
        push_policy.record_publication(&commit_sha)?;

        held.ensure_live()?;
        push_branch_with_lease(
            gateway,
            tmp_path,
            &repo_path,
            &branch,
            previous_head_sha.as_deref(),
        )?;

        tracing::info!(
            repo = %repo_name,
            file = %file_path,
            branch = %branch,
            "file created/updated successfully"
        );

        Ok(FileEditOutcome {
            previous_head_sha,
            commit_sha,
        })
    });
    let edit = async {
        let objects = super::objects::keep(repo_root, repo_id).await?;
        objects.scope(edit).await
    };
    while_in_place(db, &written_to, repo_id, edit).await
}

/// The commit that `from` names, for a branch an edit creates.
fn new_branch_start(repo_path: &std::path::Path, from: &str) -> Result<String> {
    let nothing = || {
        crate::error::invalid_request("`from` names no branch, tag or commit of this repository")
    };
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {repo_path:?}"))?;
    let id = match super::refs::resolve_client_ref(&repo, from, repo_path) {
        Ok(id) => id,
        Err(error) if error.is::<crate::error::NotFound>() => return Err(nothing()),
        Err(error) => return Err(error),
    };
    let object = id.object().with_context(|| {
        format!(
            "reading the start '{from}' of a new branch in {}",
            repo_path.display()
        )
    })?;
    // A tag may name a tree or a file.
    if object.kind != gix::object::Kind::Commit {
        return Err(nothing());
    }
    Ok(id.to_string())
}

#[derive(Debug, Clone)]
pub struct FileUpdate {
    pub path: String,
    pub content: String,
    pub expected_blob_sha: String,
}

fn repository_has_branches(repo_path: &std::path::Path) -> Result<bool> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;
    let has_branches = repo
        .references()
        .with_context(|| format!("failed to open references in repository: {:?}", repo_path))?
        .local_branches()
        .with_context(|| format!("failed to list branches in repository: {:?}", repo_path))?
        .next()
        .is_some();
    Ok(has_branches)
}

/// Refuse a new branch whose name already means something else: a tag, which the
/// branch would hide wherever a short name is read, or a full commit id, which
/// permanent links are made of (card_843fb75f436b). A branch that exists may
/// have such a name and is still read and written; `git push` can make one.
pub fn refuse_ambiguous_new_branch(repo_path: &std::path::Path, branch: &str) -> Result<()> {
    validate_edit_branch(branch)?;
    rg_git::refname::check_new_refname_length(&format!("refs/heads/{branch}"))
        .map_err(|error| crate::error::invalid_request(error.to_string()))?;
    if matches!(branch.len(), 40 | 64) && branch.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(crate::error::invalid_request(
            "a branch cannot be named like a full commit id",
        ));
    }
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;
    let tag = format!("refs/tags/{branch}");
    if repo
        .try_find_reference(tag.as_str())
        .with_context(|| format!("failed to look up {tag} in repository: {:?}", repo_path))?
        .is_some()
    {
        return Err(crate::error::conflict(format!(
            "'{branch}' is a tag; choose another name for the branch"
        )));
    }
    Ok(())
}

/// Look up a branch SHA without collapsing an absent ref into a repository
/// failure. Callers that hold a persisted branch name can report the former as
/// stale resource state while keeping an unreadable ref store as an operation
/// failure. A name git allows no branch to have names none: an imported pull
/// request records the head of a fork as `owner:branch`.
pub fn try_get_branch_sha(repo_path: &std::path::Path, branch: &str) -> Result<Option<String>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;
    let ref_name = format!("refs/heads/{branch}");
    if gix::refs::FullName::try_from(ref_name.as_str()).is_err() {
        return Ok(None);
    }
    let Some(mut reference) = repo
        .try_find_reference(ref_name.as_str())
        .with_context(|| {
            format!(
                "failed to look up {ref_name} in repository: {:?}",
                repo_path
            )
        })?
    else {
        return Ok(None);
    };
    let id = reference.peel_to_id().with_context(|| {
        format!(
            "failed to resolve {ref_name} in repository: {:?}",
            repo_path
        )
    })?;
    Ok(Some(id.to_string()))
}

/// Publish the worktree's HEAD only while the target branch still has the
/// value observed before the edit.
///
/// A normal non-forced push also rejects a stale non-fast-forward commit, but
/// the explicit lease states the real invariant: the ref itself is the CAS
/// object, including creation of an unborn branch. Re-reading after a refusal
/// turns only a genuine lost race into a typed conflict; hook, transport and
/// repository failures remain operational errors.
fn push_branch_with_lease(
    gateway: &rg_git::cli_gateway::GitCommandGateway,
    working_tree: &std::path::Path,
    repo_path: &std::path::Path,
    branch: &str,
    expected_head_sha: Option<&str>,
) -> Result<()> {
    validate_edit_branch(branch)?;

    let push_url = path_to_git_url(repo_path).context("failed to convert repo path to git URL")?;
    let destination = format!("HEAD:refs/heads/{branch}");
    let lease = match expected_head_sha {
        Some(expected) => format!("--force-with-lease=refs/heads/{branch}:{expected}"),
        None => format!("--force-with-lease=refs/heads/{branch}:"),
    };
    let output = gateway
        .run_with_env(
            &[
                "push",
                &lease,
                &rg_git::invocation::receive_pack_option(),
                &push_url,
                "--",
                &destination,
            ],
            Some(working_tree),
            &[rg_git::kept_refs::SKIP_GONE_REFS],
        )
        .context("git push failed")?;
    if output.success() {
        return Ok(());
    }

    let actual_head = try_get_branch_sha(repo_path, branch)?;
    if actual_head.as_deref() != expected_head_sha {
        return Err(crate::error::conflict(
            "branch head changed while publishing the commit",
        ));
    }

    bail!("git push failed: {}", output.stderr_str())
}

/// Confirm that a persisted branch still names the expected commit before an
/// operation starts a working clone. A missing ref is stale PR state; an error
/// opening or resolving the repository remains an operational failure.
fn ensure_expected_branch_head(
    repo_path: &std::path::Path,
    branch: &str,
    expected_head_sha: &str,
) -> Result<()> {
    let actual_head = try_get_branch_sha(repo_path, branch)?
        .ok_or_else(|| crate::error::conflict(format!("branch '{branch}' no longer exists")))?;
    if actual_head != expected_head_sha {
        return Err(crate::error::conflict(format!(
            "branch head changed: expected {expected_head_sha}, got {actual_head}"
        )));
    }
    Ok(())
}

/// Update multiple existing files and publish them as one commit.
///
/// The branch head and every touched blob are checked before writing. The
/// normal fast-forward push is the final concurrency guard if the branch moves
/// after those checks. Callers must supply the typed server-side policy built
/// through `branch_protection_rejected_refs`; the created commit is verified
/// against its signed-commit half immediately before the ref move.
// Wide by design: threads the full write-a-commit context (repo identity, files, author).
#[allow(clippy::too_many_arguments)]
pub fn update_files_in_commit(
    owner: &str,
    repo_name: &str,
    branch: &str,
    expected_head_sha: &str,
    updates: &[FileUpdate],
    message: &str,
    author_name: &str,
    author_email: &str,
    repo_root: &std::path::Path,
    push_policy: &ServerSideCommitPolicy,
) -> Result<String> {
    if updates.is_empty() {
        bail!("at least one file update is required");
    }
    validate_edit_branch(branch)?;
    let repo_path = repo_root.join(format!("{owner}/{repo_name}.git"));
    if !repo_path.exists() {
        bail!("repository path not found: {:?}", repo_path);
    }
    ensure_expected_branch_head(&repo_path, branch, expected_head_sha)?;

    let mut unique_paths = HashSet::new();
    for update in updates {
        validate_repo_file_path(&update.path)?;
        if !unique_paths.insert(update.path.as_str()) {
            bail!("duplicate file update: {}", update.path);
        }
        let expected = &update.expected_blob_sha;
        match read_path_entry(&repo_path, expected_head_sha, &update.path)? {
            Some(PathEntry::File(current) | PathEntry::Link(current)) if current != *expected => {
                return Err(crate::error::conflict(format!(
                    "file SHA mismatch for {}: expected {expected}, got {current}",
                    update.path
                )));
            }
            Some(PathEntry::Link(_)) => return Err(not_a_file("a symbolic link")),
            Some(PathEntry::File(_)) => {}
            Some(PathEntry::NotAFile(what)) => return Err(not_a_file(what)),
            None | Some(PathEntry::Beneath(_)) => {
                return Err(crate::error::conflict(format!(
                    "{} is not in commit {expected_head_sha}",
                    update.path
                )));
            }
        }
    }

    let tmp = StagedWorktree::new(
        "commit working tree",
        &repo_path,
        crate::staging::WorktreePurpose::FileBatch,
    )?;
    let tmp_path = tmp.path();
    let gateway = rg_git::cli_gateway::global_gateway()
        .as_ref()
        .map_err(|error| anyhow::anyhow!("git CLI not available: {error}"))?;
    prepare_edit_worktree(gateway, &repo_path, tmp_path, Some(expected_head_sha))?;
    for update in updates {
        write_and_stage(gateway, tmp_path, &update.path, &update.content)?;
    }

    let commit_sha = commit_staged(gateway, tmp_path, message, author_name, author_email)?;
    push_policy.verify_created_commit(tmp_path, Some(expected_head_sha), &commit_sha)?;
    push_policy.record_publication(&commit_sha)?;

    push_branch_with_lease(
        gateway,
        tmp_path,
        &repo_path,
        branch,
        Some(expected_head_sha),
    )?;
    Ok(commit_sha)
}

/// Delete a file from a repository.
///
/// Similar to `create_or_update_file()`, but removes the file instead.
// Wide by design: threads the full write-a-commit context (repo identity, path, author).
#[allow(clippy::too_many_arguments)]
pub async fn delete_file(
    db: &DatabaseConnection,
    repo_id: i64,
    actor_id: i64,
    owner: &str,
    repo_name: &str,
    file_path: &str,
    message: &str,
    branch: &str,
    sha: &str,
    author_name: &str,
    author_email: &str,
    repo_root: &std::path::Path,
) -> Result<FileEditOutcome> {
    validate_repo_file_path(file_path)?;
    validate_edit_branch(branch)?;
    validate_commit_message(message)?;
    let push_policy = ServerSideCommitPolicy::load(db, repo_id, branch, actor_id).await?;
    let repo_path = repo_root.join(format!("{}/{}.git", owner, repo_name));
    let repo_name = repo_name.to_string();
    let file_path = file_path.to_string();
    let message = message.to_string();
    let branch = branch.to_string();
    let expected_sha = sha.to_string();
    let author_name = author_name.to_string();
    let author_email = author_email.to_string();

    let written_to = repo_path.clone();
    let edit = crate::blocking::change_repository("deleting a repository file", move || {
        // See `create_or_update_file`: a missing bare tree is ours, so it stays 5xx.
        if !repo_path.exists() {
            bail!("repository path not found: {:?}", repo_path);
        }
        let previous_head_sha = try_get_branch_sha(&repo_path, &branch)?;

        // Verify the file SHA to prevent accidental deletes.
        let Some(head) = &previous_head_sha else {
            return Err(crate::error::not_found("branch"));
        };
        match read_path_entry(&repo_path, head, &file_path)? {
            None | Some(PathEntry::Beneath(_)) => return Err(crate::error::not_found("file")),
            // Removing a submodule also rewrites `.gitmodules`, and removing a
            // directory is a recursive delete the caller never asked for: both are
            // outside what a single-file endpoint may do, so neither is attempted.
            Some(PathEntry::NotAFile(what)) => return Err(not_a_file(what)),
            Some(PathEntry::File(current) | PathEntry::Link(current))
                if current != expected_sha =>
            {
                return Err(crate::error::conflict(format!(
                    "file SHA mismatch: expected {expected_sha}, got {current}"
                )));
            }
            Some(PathEntry::File(_) | PathEntry::Link(_)) => {}
        }

        let tmp = StagedWorktree::new(
            "file-delete working tree",
            &repo_path,
            crate::staging::WorktreePurpose::FileDelete,
        )?;
        let tmp_path = tmp.path();

        let gateway = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .map_err(|e| anyhow::anyhow!("git CLI not available: {e}"))?;
        prepare_edit_worktree(gateway, &repo_path, tmp_path, Some(head.as_str()))?;

        // `--` and the literal pathspec for the same reasons as in
        // `stage_file`: read as a pattern, the name `a*.txt` deletes every file
        // it matches. `--cached`, because no file is checked out.
        gateway
            .run(
                &[
                    "--literal-pathspecs",
                    "rm",
                    "--quiet",
                    "--cached",
                    "--",
                    &file_path,
                ],
                Some(tmp_path),
            )
            .context("git rm failed")?
            .ensure_success()?;

        let commit_sha = commit_staged(gateway, tmp_path, &message, &author_name, &author_email)?;
        push_policy.verify_created_commit(tmp_path, previous_head_sha.as_deref(), &commit_sha)?;
        push_policy.record_publication(&commit_sha)?;

        push_branch_with_lease(
            gateway,
            tmp_path,
            &repo_path,
            &branch,
            previous_head_sha.as_deref(),
        )?;

        tracing::info!(
            repo = %repo_name,
            file = %file_path,
            branch = %branch,
            "file deleted successfully"
        );

        Ok(FileEditOutcome {
            previous_head_sha,
            commit_sha,
        })
    });
    let edit = async {
        let objects = super::objects::keep(repo_root, repo_id).await?;
        objects.scope(edit).await
    };
    while_in_place(db, &written_to, repo_id, edit).await
}

/// Reject a repository-relative file path before it is joined onto a working
/// tree.
///
/// [`update_files_in_commit`] has always validated its paths this way; the
/// single-file write endpoints joined the client's path onto the temp clone
/// unchecked, and `PathBuf::join` happily leaves the tree for an absolute path
/// or a `..` component — so `..%2f..%2fetc%2fcron.d%2fx` reached
/// `std::fs::write` (H-02). The path is the caller's own input, so this is a
/// typed [`crate::error::InvalidRequest`]: a real `400`, not a 5xx.
///
/// A `.git` component is refused at any depth, whatever its case. The edit is
/// made in an ordinary clone, where `.git` is that clone's own repository
/// directory: git never tracks a path inside it, yet the write would still land
/// there, in the configuration and state the `git add` and `git commit` that
/// follow read.
fn validate_repo_file_path(file_path: &str) -> Result<()> {
    let path = std::path::Path::new(file_path);
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path.components().any(|part| match part {
            std::path::Component::Normal(name) => {
                name.to_string_lossy().eq_ignore_ascii_case(".git")
            }
            _ => true,
        })
    {
        // Fixed text on purpose: the message reaches the client verbatim, and
        // echoing the rejected path back would put a caller-chosen absolute
        // path (`/etc/...`, `/tmp/...`) into a response body that H-05 tests
        // read as a storage-path leak.
        return Err(crate::error::invalid_request(
            "invalid repository file path",
        ));
    }
    // `Path` drops an empty and a `.` part, so what was checked above is not
    // yet the path the client named.
    if file_path.len() > MAX_FILE_PATH_BYTES {
        return Err(crate::error::invalid_request(format!(
            "the file path is longer than {MAX_FILE_PATH_BYTES} bytes"
        )));
    }
    if file_path.ends_with('/') {
        return Err(crate::error::invalid_request(
            "the file path ends with a slash: name a file, not a folder",
        ));
    }
    for part in file_path.split('/') {
        if part.is_empty() || part == "." {
            return Err(crate::error::invalid_request(
                "the file path has an empty or a '.' part",
            ));
        }
        if part.len() > MAX_FILE_NAME_BYTES {
            return Err(crate::error::invalid_request(format!(
                "a name in the file path is longer than {MAX_FILE_NAME_BYTES} bytes"
            )));
        }
        // The other names of `.git` on file systems that have them (`git~1`, and
        // anything after a backslash): git adds none to an index, on any system.
        if part.split('\\').any(|name| {
            !name.is_empty()
                && gix::validate::path::component(name.into(), None, GIT_NAME_CHECKS).is_err()
        }) {
            return Err(crate::error::invalid_request(
                "git reserves a name in the file path for itself",
            ));
        }
    }
    Ok(())
}

/// The longest name of one file that the disks this server checks files out on
/// can hold.
const MAX_FILE_NAME_BYTES: usize = 255;

/// The longest path of a file in a repository. A system call takes 4096 bytes,
/// and the working tree the file is written into has a path of its own.
const MAX_FILE_PATH_BYTES: usize = 3072;

/// The checks git makes of a name before it puts it into an index, without
/// those it makes on Windows alone.
const GIT_NAME_CHECKS: gix::validate::path::component::Options =
    gix::validate::path::component::Options {
        protect_windows: false,
        protect_hfs: true,
        protect_ntfs: true,
    };

/// Refuse a commit message with nothing in it, which `git commit` does not take.
fn validate_commit_message(message: &str) -> Result<()> {
    if message.trim().is_empty() {
        return Err(crate::error::invalid_request("the commit message is empty"));
    }
    Ok(())
}

/// Commit what is staged in `worktree` and return the new commit's id. A staged
/// tree that is the parent's is refused as a [`crate::error::Conflict`]: only
/// git can tell, because what it stores of a file may differ from what was
/// written (`.gitattributes`).
fn commit_staged(
    gateway: &rg_git::cli_gateway::GitCommandGateway,
    worktree: &std::path::Path,
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<String> {
    // The caller's message has been checked. Git's own idea of an empty one
    // takes in a message of sign-offs alone.
    let identity = git_identity_env(author_name, author_email);
    let committed = gateway
        .run_with_env(
            &["commit", "--allow-empty-message", "-m", message],
            Some(worktree),
            &identity,
        )
        .context("git commit failed")?;
    if !committed.success() {
        if refused_for_no_change(gateway, worktree, &committed)? {
            return Err(crate::error::conflict(
                "the edit does not change the file, so there is nothing to commit",
            ));
        }
        committed.ensure_success()?;
    }
    let repo =
        rg_git::repository::open(worktree).context("failed to open the working tree of an edit")?;
    let head = repo
        .head_id()
        .context("failed to read the commit of an edit")?;
    Ok(head.to_string())
}

/// Whether git made no commit because nothing staged differs from the parent.
///
/// It says so with the status 1, and so do other refusals, hence the look at the
/// index. That look alone is not enough either: a commit that failed after it
/// moved `HEAD` leaves no difference behind, and ends with another status.
fn refused_for_no_change(
    gateway: &rg_git::cli_gateway::GitCommandGateway,
    worktree: &std::path::Path,
    refused: &rg_git::cli_gateway::GitOutput,
) -> Result<bool> {
    if refused.status.code() != Some(1) {
        return Ok(false);
    }
    let staged = gateway.run(&["diff", "--cached", "--quiet"], Some(worktree))?;
    Ok(staged.success())
}

/// Make `worktree` a repository in which one edit of `start` can be committed:
/// its `HEAD` and index are at that commit, and no file is checked out. Without
/// `start` it is as empty as `repo_path` is.
///
/// The objects are borrowed from `repo_path`, not copied, so this costs the same
/// whatever the history weighs. A clone here cost every saved file as much time
/// and disk as the whole repository (card_cfb5003addb3). What the edit creates
/// stays in `worktree` until [`push_branch_with_lease`] publishes it, so an edit
/// that is refused leaves nothing behind.
fn prepare_edit_worktree(
    gateway: &rg_git::cli_gateway::GitCommandGateway,
    repo_path: &std::path::Path,
    worktree: &std::path::Path,
    start: Option<&str>,
) -> Result<()> {
    // `--shared` is for a path: git copies from a `file://` address.
    let source = std::fs::canonicalize(repo_path)
        .with_context(|| format!("failed to canonicalize path: {:?}", repo_path))?;
    let (source, target) = (source.to_string_lossy(), worktree.to_string_lossy());
    gateway
        .run(
            &[
                "clone",
                "--quiet",
                "--shared",
                "--no-checkout",
                "--no-tags",
                "--single-branch",
                "--",
                &source,
                &target,
            ],
            None,
        )
        .context("git clone failed")?
        .ensure_success()?;

    // The commit records the index, so whatever the index lacks the commit
    // deletes: it has to hold the whole tree (card_25220b69c295).
    if let Some(start) = start {
        gateway
            .run(&["reset", "--quiet", "--mixed", start], Some(worktree))
            .context("git reset failed")?
            .ensure_success()?;
    }

    // `git add` takes a file for what a checkout made of it and undoes that. The
    // text of an edit is what git stores, though, and that is UTF-8 whatever
    // encoding a checkout gives the file. This file outranks `.gitattributes`.
    let info = worktree.join(".git/info");
    let attributes = info.join("attributes");
    std::fs::create_dir_all(&info)
        .and_then(|()| std::fs::write(&attributes, "* !working-tree-encoding\n"))
        .map_err(|error| temp_tree_error("edit working tree", &attributes, &error))
}

/// Put `content` at `file_path` of a worktree of [`prepare_edit_worktree`] and
/// stage it. Nothing committed is checked out there, so no link of the
/// repository can lead the write elsewhere; the caller has refused a path that
/// is one or goes through one.
fn write_and_stage(
    gateway: &rg_git::cli_gateway::GitCommandGateway,
    worktree: &std::path::Path,
    file_path: &str,
    content: &str,
) -> Result<()> {
    validate_repo_file_path(file_path)?;
    let full_path = worktree.join(file_path);
    if let Some(parent) = full_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| temp_tree_error("edit working tree", parent, &error))?;
    }
    std::fs::write(&full_path, content)
        .map_err(|error| temp_tree_error("edited file", &full_path, &error))?;
    stage_file(gateway, worktree, file_path)
}

/// Stage one file by its name. `--literal-pathspecs`, because the name is no
/// pattern: `a*.txt` and `:notes` are names a file may have. `--force`, because
/// `.gitignore` is there for what nobody named, and this file was. Without
/// `core.fileMode` a file keeps the mode the index has for it: the one just
/// written says nothing of whether it is to be run.
fn stage_file(
    gateway: &rg_git::cli_gateway::GitCommandGateway,
    worktree: &std::path::Path,
    file_path: &str,
) -> Result<()> {
    // `--` before the client path: `validate_repo_file_path` lets a leading `-`
    // through, so without the separator git parses `-rf`/`--renormalize`/… as an
    // option instead of a pathspec — the argument-injection class closed in
    // `download_archive`.
    gateway
        .run(
            &[
                "-c",
                "core.fileMode=false",
                "--literal-pathspecs",
                "add",
                "--force",
                "--",
                file_path,
            ],
            Some(worktree),
        )
        .context("git add failed")?
        .ensure_success()
}

fn validate_edit_branch(branch: &str) -> Result<()> {
    rg_git::refname::validate_branch_name(branch)
        .map_err(|_| crate::error::invalid_request("invalid branch name"))
}

#[cfg(test)]
mod file_path_validation_tests {
    use super::validate_repo_file_path;

    fn refused(path: &str) -> bool {
        validate_repo_file_path(path)
            .expect_err(path)
            .downcast_ref::<crate::error::InvalidRequest>()
            .is_some()
    }

    #[test]
    fn a_path_inside_the_clones_git_directory_is_refused() {
        for path in [
            ".git/config",
            ".git/hooks/post-commit",
            ".GIT/config",
            ".Git",
            "sub/.git",
            "a/.git/b",
        ] {
            assert!(refused(path), "{path}");
        }
    }

    #[test]
    fn names_that_only_resemble_the_git_directory_stay_editable() {
        for path in [
            ".gitignore",
            ".gitattributes",
            ".github/workflows/ci.yml",
            "docs/.gitkeep",
            "git/config",
            "x.git/config",
            "src/.git-hooks/pre-commit",
        ] {
            validate_repo_file_path(path).expect(path);
        }
    }

    #[test]
    fn empty_absolute_and_parent_paths_stay_refused() {
        for path in ["", "/etc/passwd", "../outside", "a/../../outside", "./a"] {
            assert!(refused(path), "{path:?}");
        }
    }

    /// card_a4705474e77b: `Path` drops an empty and a `.` part, so `notes/`
    /// passed as `notes` and then failed as a directory that is not there.
    #[test]
    fn a_path_with_an_empty_part_is_refused() {
        for path in ["notes/", "docs//guide.md", "docs/./guide.md", "docs/."] {
            assert!(refused(path), "{path:?}");
        }
    }

    /// What git will not add to an index, or no disk can hold, is a path to
    /// refuse and not a failure to report.
    #[test]
    fn a_name_git_or_the_disk_refuses_is_refused() {
        let long = "x".repeat(256);
        let deep = "folder/".repeat(500) + "file";
        for path in [
            "git~1/config",
            ".git./config",
            ".git /config",
            ".git:x",
            "a\\.git",
            &long,
            &deep,
        ] {
            assert!(refused(path), "{path:?}");
        }
        for path in [
            "git~2.txt",
            "con.txt",
            "a:b.txt",
            "a\\b",
            "what?.md",
            &long[1..],
        ] {
            validate_repo_file_path(path).expect(path);
        }
    }
}

#[cfg(test)]
mod staged_commit_tests {
    use super::*;

    /// What a person calls themselves, and what they write about an edit, is
    /// text of the commit and never an argument of `git commit`.
    #[test]
    fn a_name_or_a_message_that_looks_like_an_option_is_only_text() {
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = gateway.run(args, Some(worktree.path())).unwrap();
            assert!(output.success(), "git {args:?}: {}", output.stderr_str());
            output.stdout_str().trim().to_string()
        };
        git(&["init", "--quiet"]);
        std::fs::write(worktree.path().join("README.md"), "text\n").unwrap();
        git(&["add", "."]);

        let commit = commit_staged(
            gateway,
            worktree.path(),
            "--dry-run",
            "--amend",
            "--reset-author",
        )
        .unwrap();

        assert_eq!(
            git(&["log", "-1", "--format=%H|%an|%ae|%cn|%ce|%s"]),
            format!("{commit}|--amend|--reset-author|--amend|--reset-author|--dry-run")
        );
    }

    /// A repository with one commit and nothing staged beyond it.
    fn committed() -> tempfile::TempDir {
        let worktree = tempfile::tempdir().unwrap();
        for args in [&["init", "--quiet"][..], &["add", "."]] {
            std::fs::write(worktree.path().join("README.md"), "text\n").unwrap();
            run(&worktree, args);
        }
        commit(&worktree).unwrap();
        worktree
    }

    fn run(worktree: &tempfile::TempDir, args: &[&str]) -> String {
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        let output = gateway.run(args, Some(worktree.path())).unwrap();
        assert!(output.success(), "git {args:?}: {}", output.stderr_str());
        output.stdout_str().trim().to_string()
    }

    fn commit(worktree: &tempfile::TempDir) -> Result<String> {
        let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
        commit_staged(gateway, worktree.path(), "edit", "A", "a@example.com")
    }

    #[test]
    fn an_edit_that_changes_nothing_is_a_conflict() {
        let worktree = committed();
        let head = run(&worktree, &["rev-parse", "HEAD"]);

        let error = commit(&worktree).unwrap_err();

        assert!(error.is::<crate::error::Conflict>(), "{error:#}");
        assert_eq!(
            error.to_string(),
            "the edit does not change the file, so there is nothing to commit"
        );
        assert_eq!(run(&worktree, &["rev-parse", "HEAD"]), head);
    }

    /// Git refuses a commit for other reasons too, and the caller would believe
    /// that the edit is there already. With nothing staged as well: a commit
    /// that failed after it moved `HEAD` looks just like that.
    #[test]
    fn a_commit_git_could_not_make_is_no_edit_without_a_change() {
        for changed in [true, false] {
            let worktree = committed();
            if changed {
                std::fs::write(worktree.path().join("README.md"), "other\n").unwrap();
                run(&worktree, &["add", "."]);
            }
            std::fs::write(worktree.path().join(".git/index.lock"), "").unwrap();

            let error = commit(&worktree).unwrap_err();

            assert!(
                !error.is::<crate::error::Conflict>(),
                "{changed}: {error:#}"
            );
            assert!(
                format!("{error:#}").contains("index.lock"),
                "{changed}: {error:#}"
            );
        }
    }
}

#[cfg(test)]
mod file_edit_ref_tests {
    use super::{
        create_or_update_file, push_branch_with_lease, StagedWorktree, MAX_BLOB_API_BYTES,
    };
    use std::path::Path;
    use std::sync::{Arc, Barrier};

    fn git_ok(
        gateway: &rg_git::cli_gateway::GitCommandGateway,
        args: &[&str],
        cwd: &Path,
    ) -> String {
        let output = gateway.run(args, Some(cwd)).unwrap();
        assert!(
            output.success(),
            "git {args:?} failed: {}",
            output.stderr_str()
        );
        output.stdout_str().trim().to_string()
    }

    #[tokio::test]
    async fn invalid_branch_and_oversized_content_stop_before_repository_work() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let oversized = "x".repeat(MAX_BLOB_API_BYTES as usize + 1);

        let invalid = create_or_update_file(
            &db,
            1,
            1,
            "owner",
            "repo",
            "README.md",
            "body",
            "message",
            "main^",
            None,
            None,
            "author",
            "author@example.invalid",
            root.path(),
        )
        .await
        .unwrap_err();
        assert!(
            invalid
                .downcast_ref::<crate::error::InvalidRequest>()
                .is_some(),
            "{invalid:#}"
        );

        let too_large = create_or_update_file(
            &db,
            1,
            1,
            "owner",
            "repo",
            "README.md",
            &oversized,
            "message",
            "main",
            None,
            None,
            "author",
            "author@example.invalid",
            root.path(),
        )
        .await
        .unwrap_err();
        assert!(
            too_large
                .downcast_ref::<crate::error::PayloadTooLarge>()
                .is_some(),
            "{too_large:#}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_contents_file_edits_keeps_worktree_cleanup_attached_to_blocking_work() {
        use std::time::Duration;

        let directory = tempfile::tempdir().expect("tempdir");
        let bare_repo = directory.path().join("owner/repo.git");
        std::fs::create_dir_all(&bare_repo).expect("bare repository fixture");

        for (operation_name, worktree_name, purpose) in [
            (
                "test file edit",
                "file-edit working tree",
                crate::staging::WorktreePurpose::FileEdit,
            ),
            (
                "test file delete",
                "file-delete working tree",
                crate::staging::WorktreePurpose::FileDelete,
            ),
        ] {
            let release = Arc::new(Barrier::new(2));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let operation_release = Arc::clone(&release);
            let operation_repo = bare_repo.clone();
            let operation = tokio::spawn(async move {
                crate::blocking::run_blocking_git(operation_name, move || {
                    let worktree = StagedWorktree::new(worktree_name, &operation_repo, purpose)?;
                    entered_tx
                        .send(worktree.path().to_path_buf())
                        .expect("test still awaits the worktree path");
                    operation_release.wait();
                    Ok(())
                })
                .await
            });

            let worktree = entered_rx.await.expect("blocking file edit starts");
            operation.abort();
            assert!(
                operation
                    .await
                    .expect_err("the file-edit waiter was aborted")
                    .is_cancelled(),
                "the request must be cancelled while blocking work owns the worktree"
            );
            release.wait();

            for _ in 0..100 {
                if !worktree.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                !worktree.exists(),
                "cancelled {operation_name} leaked its worktree at {}",
                worktree.display()
            );
        }
    }

    #[test]
    fn parallel_branch_publish_has_one_winner_and_one_typed_conflict() {
        let Ok(gateway) = rg_git::cli_gateway::global_gateway().as_ref() else {
            eprintln!("skipping branch CAS test: git is unavailable");
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("work");
        let bare = temp.path().join("target.git");
        let left = temp.path().join("left");
        let right = temp.path().join("right");
        std::fs::create_dir_all(&work).unwrap();

        git_ok(gateway, &["init", "-q", "-b", "main"], &work);
        git_ok(gateway, &["config", "user.name", "Test"], &work);
        git_ok(
            gateway,
            &["config", "user.email", "test@example.invalid"],
            &work,
        );
        git_ok(gateway, &["config", "commit.gpgsign", "false"], &work);
        std::fs::write(work.join("base.txt"), "base\n").unwrap();
        git_ok(gateway, &["add", "base.txt"], &work);
        git_ok(gateway, &["commit", "-q", "-m", "base"], &work);

        let work_s = work.to_str().unwrap();
        let bare_s = bare.to_str().unwrap();
        git_ok(
            gateway,
            &["clone", "-q", "--bare", work_s, bare_s],
            temp.path(),
        );
        for clone in [&left, &right] {
            git_ok(
                gateway,
                &["clone", "-q", bare_s, clone.to_str().unwrap()],
                temp.path(),
            );
            git_ok(gateway, &["config", "user.name", "Test"], clone);
            git_ok(
                gateway,
                &["config", "user.email", "test@example.invalid"],
                clone,
            );
            git_ok(gateway, &["config", "commit.gpgsign", "false"], clone);
        }

        let base_sha = git_ok(gateway, &["rev-parse", "refs/heads/main"], &bare);
        std::fs::write(left.join("left.txt"), "left\n").unwrap();
        git_ok(gateway, &["add", "left.txt"], &left);
        git_ok(gateway, &["commit", "-q", "-m", "left"], &left);
        std::fs::write(right.join("right.txt"), "right\n").unwrap();
        git_ok(gateway, &["add", "right.txt"], &right);
        git_ok(gateway, &["commit", "-q", "-m", "right"], &right);

        let barrier = Arc::new(Barrier::new(3));
        let launch = |working_tree: std::path::PathBuf| {
            let barrier = Arc::clone(&barrier);
            let bare = bare.clone();
            let base_sha = base_sha.clone();
            std::thread::spawn(move || {
                barrier.wait();
                push_branch_with_lease(gateway, &working_tree, &bare, "main", Some(&base_sha))
            })
        };
        let left_push = launch(left);
        let right_push = launch(right);
        barrier.wait();

        let outcomes = [left_push.join().unwrap(), right_push.join().unwrap()];
        assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| {
                    outcome
                        .as_ref()
                        .err()
                        .and_then(|error| error.downcast_ref::<crate::error::Conflict>())
                        .is_some()
                })
                .count(),
            1,
            "the losing writer must receive a typed conflict: {outcomes:?}"
        );

        let tree = git_ok(
            gateway,
            &["ls-tree", "-r", "--name-only", "refs/heads/main"],
            &bare,
        );
        assert!(tree.lines().any(|path| path == "base.txt"));
        assert_eq!(
            ["left.txt", "right.txt"]
                .into_iter()
                .filter(|path| tree.lines().any(|entry| entry == *path))
                .count(),
            1,
            "only the acknowledged winner may move the branch: {tree}"
        );
    }
}

/// What a committed tree holds at the path a write endpoint was pointed at.
///
/// The three write call sites all need the same distinction and none of them
/// may reach for the object store to make it: a gitlink's oid names a commit in
/// the submodule's *own* repository, so it is normally absent here, and asking
/// for the object turns a healthy tree into a storage failure.
enum PathEntry {
    /// A blob, regular or executable. Carries the SHA a client's precondition is
    /// compared against.
    File(String),
    /// A symbolic link, with the SHA of its blob: the read endpoints show it as
    /// they do a file. It can be deleted. Text cannot be saved over it, for what
    /// that was meant to change is the link or the file it leads to.
    Link(String),
    /// The path resolves, but not to a file. Carries the noun the client is
    /// told, so the answer names what the repository really holds instead of a
    /// mode number.
    NotAFile(&'static str),
    /// The path goes on beneath something that is no folder, so nothing is or
    /// can be there. Carries the noun, as [`Self::NotAFile`] does.
    Beneath(&'static str),
}

/// Read what a commit holds at `file_path`, or `None` when the path is not in
/// that commit.
///
/// The outcomes have to stay apart at the type level: callers used to end this
/// lookup with `.ok()`, which turned "this repository cannot be opened" into
/// "the file is not there" — the same collapse card_aa048c2956b1 fixed on the
/// read endpoints, one write endpoint over. `Some(NotAFile(..))` is the third
/// outcome that used to hide inside the failure: a path that is there and is
/// not a file.
fn read_path_entry(
    repo_path: &std::path::Path,
    commit: &str,
    file_path: &str,
) -> Result<Option<PathEntry>> {
    let repo = rg_git::repository::open(repo_path)
        .with_context(|| format!("failed to open repository: {:?}", repo_path))?;
    let id = gix::ObjectId::from_hex(commit.as_bytes())
        .with_context(|| format!("'{commit}' is not a commit id"))?;
    let tree = repo
        .find_object(id)
        .with_context(|| format!("failed to read commit {commit}"))?
        .peel_to_tree()
        .with_context(|| format!("failed to read the tree of commit {commit}"))?;

    // One part at a time: `Tree::lookup_entry_by_path` reads whatever a part
    // names as a tree, so a path under a file, or under a submodule whose commit
    // lives elsewhere, came back as a broken object store.
    let mut parts = file_path.split('/').peekable();
    let mut folder = tree;
    let entry = loop {
        let Some(part) = parts.next() else {
            return Ok(None);
        };
        let Some(entry) = folder
            .lookup_entry([part])
            .with_context(|| format!("failed to look up {file_path} in commit {commit}"))?
        else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            break entry;
        }
        let beneath = match entry.mode().kind() {
            gix::object::tree::EntryKind::Tree => {
                folder = entry
                    .object()
                    .with_context(|| format!("failed to read {file_path} in commit {commit}"))?
                    .try_into_tree()
                    .with_context(|| format!("failed to read {file_path} in commit {commit}"))?;
                continue;
            }
            gix::object::tree::EntryKind::Blob | gix::object::tree::EntryKind::BlobExecutable => {
                "a file"
            }
            gix::object::tree::EntryKind::Link => "a symbolic link",
            gix::object::tree::EntryKind::Commit => "a submodule",
        };
        return Ok(Some(PathEntry::Beneath(beneath)));
    };

    // Classify from the mode the tree committed, BEFORE any object lookup. An
    // exhaustive match rather than `is_blob()`: a new `EntryKind` has to be
    // decided on here, not silently absorbed into one of the two answers.
    let kind = entry.mode().kind();
    let what = match kind {
        gix::object::tree::EntryKind::Blob
        | gix::object::tree::EntryKind::BlobExecutable
        | gix::object::tree::EntryKind::Link => {
            // Return the tree's SHA, but first force the object lookup: a
            // dangling *blob* entry is a storage fault, not a file the client
            // may safely recreate. Only reachable for modes whose object is
            // supposed to live in this repository.
            entry
                .object()
                .with_context(|| format!("failed to read {file_path} in commit {commit}"))?;
            let sha = entry.object_id().to_string();
            return Ok(Some(match kind {
                gix::object::tree::EntryKind::Link => PathEntry::Link(sha),
                _ => PathEntry::File(sha),
            }));
        }
        gix::object::tree::EntryKind::Tree => "a directory",
        gix::object::tree::EntryKind::Commit => "a submodule",
    };
    Ok(Some(PathEntry::NotAFile(what)))
}

/// The one sentence all three write call sites give a client that pointed a
/// file operation at something that is not a file.
fn not_a_file(what: &'static str) -> anyhow::Error {
    crate::error::invalid_request(format!("path is {what}, not a file"))
}

#[cfg(test)]
mod path_diagnostic_tests {
    use super::*;

    /// The staged-tree path is generated per call and named by nothing the
    /// caller sent, so the message has to carry both halves an operator needs:
    /// which directory failed, and the setting that says where it lives.
    ///
    /// The remedy has to be the storage root, not `TMPDIR`: these trees are
    /// staged beside the bare repository now, and a hint pointing at the
    /// temporary directory would send the operator to widen a directory the
    /// server no longer writes to.
    #[test]
    fn temp_tree_error_names_the_directory_and_the_setting_that_moves_it() {
        let dir = tempfile::tempdir().unwrap();
        let occupied = dir.path().join("occupied");
        std::fs::write(&occupied, b"file").unwrap();
        let tmp = occupied.join(crate::staging::worktree_staging_name(
            "notes",
            crate::staging::WorktreePurpose::FileEdit,
            uuid::Uuid::new_v4(),
        ));

        let error = std::fs::create_dir_all(&tmp).expect_err("a file cannot host a subdirectory");
        let rendered = temp_tree_error("file-edit working tree", &tmp, &error).to_string();

        assert!(rendered.contains(&tmp.display().to_string()), "{rendered}");
        assert!(rendered.contains("repo_root"), "{rendered}");
        assert!(
            !rendered.contains("TMPDIR"),
            "the remedy still sends the operator at a directory the server does not \
             stage into: {rendered}"
        );
    }

    /// A permission failure trades the caller remedy for the uid diagnostic in
    /// [`describe_path_error`]; for a staged tree both matter, so the
    /// storage-root hint has to survive alongside it.
    #[cfg(unix)]
    #[test]
    fn temp_tree_error_keeps_the_storage_root_hint_on_a_permission_failure() {
        let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let rendered = temp_tree_error(
            "commit working tree",
            std::path::Path::new("/srv/plombir-git/octocat/.notes.git.worktree-files-1"),
            &error,
        )
        .to_string();

        assert!(rendered.contains("this process runs as uid="), "{rendered}");
        assert!(rendered.contains("repo_root"), "{rendered}");
    }

    /// A working tree that outlives its request is a whole clone of the
    /// repository, under a UUID no log can tie back to anything — so no error
    /// path may return without it being gone.
    ///
    /// `auto_init_repo` pushes into the bare path it is handed; pointing it at
    /// an ordinary directory fails that push after the tree has been built,
    /// which is the branch that used to `bail!` straight past the cleanup. A
    /// machine with no `git` at all fails earlier inside the same body, and the
    /// assertion holds either way — which is the point of one cleanup tail
    /// rather than a `discard_dir` per branch.
    ///
    /// The push target is named `<name>.git` because that is what the tree is
    /// now staged beside: a sandbox of its own, so this never has to redirect
    /// process-wide `TMPDIR` while another test calls `tempfile::tempdir()`.
    #[test]
    fn a_failed_auto_init_leaves_no_working_tree_behind() {
        let sandbox = tempfile::tempdir().expect("create sandbox");
        let namespace = sandbox.path().join("octocat");
        std::fs::create_dir_all(&namespace).expect("create the namespace directory");

        let not_a_repo = namespace.join("notes.git");
        std::fs::create_dir_all(&not_a_repo).expect("create the push target");

        let outcome = auto_init_repo(
            &not_a_repo,
            "notes",
            "",
            "main",
            None,
            None,
            Some("default"),
            "alice",
            "Alice",
            "alice@example.com",
        );

        let leftovers: Vec<String> = std::fs::read_dir(&namespace)
            .expect("read the namespace directory")
            .map(|entry| {
                entry
                    .expect("namespace entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| crate::staging::SiblingSpoolTree::Worktree.matches(name))
            .collect();

        let error =
            outcome.expect_err("pushing into a directory that is not a repository must fail");
        assert!(
            leftovers.is_empty(),
            "the failed auto-init left a working tree behind: {leftovers:?} \
             (it failed with: {error:#})"
        );
    }

    /// The rollback of a repository directory is best-effort, and the operator
    /// only ever sees the failure that triggered it — so when the rollback
    /// fails too, the log line is the sole record of a name that can no longer
    /// be created, and it has to carry the path and that consequence.
    #[test]
    fn a_failed_repo_dir_rollback_names_the_path_and_what_it_blocks() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for CapturedLogs {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
            type Writer = CapturedLogs;

            fn make_writer(&self) -> Self::Writer {
                self.clone()
            }
        }

        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let sandbox = tempfile::tempdir().expect("create sandbox");
        // A regular file is a directory removal that fails for a reason other
        // than "already gone" — no permission games, no root-vs-user surprise.
        let not_a_directory = sandbox.path().join("notes.git");
        std::fs::write(&not_a_directory, b"not a directory").expect("write the stand-in");

        let made = DirectoryId::of(&not_a_directory).expect("look at the stand-in");
        discard_unreferenced_repo_dir(&not_a_directory, &made, &recreate_blocked_by("notes"));

        let rendered = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert!(
            rendered.contains(&not_a_directory.display().to_string()),
            "{rendered}"
        );
        assert!(
            rendered.contains("creating notes will keep failing"),
            "{rendered}"
        );
        assert!(not_a_directory.exists(), "nothing was removed, as expected");
    }

    /// The common case is not a failure: a rollback of a directory that is
    /// already gone is the normal outcome of a step that failed before creating
    /// anything, and must stay silent rather than cry wolf.
    #[test]
    fn rolling_back_an_absent_repo_dir_says_nothing() {
        let sandbox = tempfile::tempdir().expect("create sandbox");
        discard_unreferenced_repo_dir(
            &sandbox.path().join("never-existed.git"),
            &DirectoryId::of(sandbox.path()).expect("look at the sandbox"),
            &recreate_blocked_by("never-existed"),
        );
    }
}

#[cfg(test)]
mod repository_fts_tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseBackend, EntityTrait, Statement};

    async fn fixture(name: &str) -> (tempfile::TempDir, DatabaseConnection, i64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join(format!("{name}.db"));
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", db_path.display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            60,
            2,
        )
        .await
        .expect("connect sqlite");
        rg_db::run_migrations(&db).await.expect("run migrations");
        let user = rg_db::ops::user_ops::create_user(
            &db,
            name,
            &format!("{name}@example.invalid"),
            "",
            name,
        )
        .await
        .expect("create user");
        (dir, db, user.id)
    }

    fn create_options(owner_id: i64, name: &str, description: &str) -> CreateRepoOptions {
        CreateRepoOptions {
            by: None,
            owner_id,
            name: name.to_string(),
            description: Some(description.to_string()),
            is_private: false,
            org_id: None,
            default_branch: Some("main".to_string()),
            auto_init: false,
            gitignores: None,
            license: None,
            readme: None,
            issue_labels: None,
            owner_display_name: String::new(),
            git_author_name: None,
            git_author_email: None,
        }
    }

    async fn repo_fts_snapshot(db: &DatabaseConnection, repo_id: i64) -> Option<(String, String)> {
        db.query_one_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT name, description FROM repos_fts WHERE rowid = ?",
            [repo_id.into()],
        ))
        .await
        .expect("read repository FTS row")
        .map(|row| {
            (
                row.try_get("", "name").expect("decode FTS name"),
                row.try_get("", "description")
                    .expect("decode FTS description"),
            )
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn late_create_completion_cannot_overwrite_newer_repository_fts_snapshot() {
        let (dir, db, owner_id) = fixture("repoftsrace").await;
        let (committed_tx, committed_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let first_db = db.clone();
        let repo_root = dir.path().join("repos");
        let first = tokio::spawn(async move {
            create_repo_with_post_commit(
                &first_db,
                create_options(owner_id, "stale-repo", "stale alpha description"),
                &repo_root,
                move || async move {
                    committed_tx.send(()).expect("announce source commit");
                    release_rx.await.expect("release late create");
                },
            )
            .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(10), committed_rx)
            .await
            .expect("repository create did not commit in time")
            .expect("repository create dropped its commit signal");
        let committed = repo_ops::find_personal_by_owner_and_name(&db, owner_id, "stale-repo")
            .await
            .expect("read committed repository")
            .expect("repository exists before rename");
        let repo_id = committed.id;
        let mut renamed: RepoActiveModel = committed.into();
        renamed.name = Set("fresh-repo".to_string());
        renamed.description = Set(Some("fresh beta description".to_string()));
        renamed.updated_at = Set(Utc::now());
        renamed
            .update(&db)
            .await
            .expect("rename repository source row");

        assert_eq!(
            repo_fts_snapshot(&db, repo_id).await,
            Some((
                "fresh-repo".to_string(),
                "fresh beta description".to_string()
            ))
        );
        release_tx.send(()).expect("release late repository create");
        first
            .await
            .expect("repository create task panicked")
            .expect("repository create succeeds");

        assert_eq!(
            repo_fts_snapshot(&db, repo_id).await,
            Some((
                "fresh-repo".to_string(),
                "fresh beta description".to_string()
            )),
            "a late create replayed its stale source snapshot into repository FTS"
        );
        assert!(
            repo_ops::find_personal_by_owner_and_name(&db, owner_id, "fresh-repo")
                .await
                .expect("read renamed repository")
                .is_some()
        );
    }

    #[tokio::test]
    async fn soft_delete_and_restore_are_owned_by_the_repository_trigger() {
        let (dir, db, owner_id) = fixture("repoftsdelete").await;
        let repo = create_repo_with_opts(
            &db,
            create_options(owner_id, "live-repo", "live description"),
            &dir.path().join("repos"),
        )
        .await
        .expect("create repository");
        assert!(repo_fts_snapshot(&db, repo.id).await.is_some());

        repo_ops::soft_delete_unless_mirror_syncing(
            &db,
            repo.id,
            Utc::now() - rg_db::ops::mirror_ops::SYNC_LEASE_STALE_AFTER,
        )
        .await
        .expect("soft-delete repository source row");
        assert_eq!(
            repo_fts_snapshot(&db, repo.id).await,
            None,
            "soft-delete left the trigger-owned FTS row behind"
        );

        let deleted = rg_db::entities::repository::Entity::find_by_id(repo.id)
            .one(&db)
            .await
            .expect("read raw soft-deleted row")
            .expect("soft-deleted row still exists");
        let mut restored: RepoActiveModel = deleted.into();
        restored.deleted_at = Set(None);
        restored.name = Set("restored-repo".to_string());
        restored.description = Set(Some("restored description".to_string()));
        restored.updated_at = Set(Utc::now());
        restored
            .update(&db)
            .await
            .expect("restore repository source row");

        assert_eq!(
            repo_fts_snapshot(&db, repo.id).await,
            Some((
                "restored-repo".to_string(),
                "restored description".to_string()
            )),
            "restoring the source row did not recreate its FTS snapshot"
        );
    }
}

#[cfg(test)]
mod repository_deletion_tests {
    use super::*;
    use crate::blob_storage::{
        BlobMetadata, BlobStorageError, LocalBlobStorage, Result as BlobResult,
    };
    use crate::package_registry::oci::storage::OciStorage;
    use futures::future::BoxFuture;
    use sea_orm::{ConnectOptions, ConnectionTrait, Database};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl tracing_subscriber::fmt::MakeWriter<'_> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&self) -> Self::Writer {
            self.clone()
        }
    }

    struct RestoreFailingStorage {
        inner: LocalBlobStorage,
    }

    impl BlobStorage for RestoreFailingStorage {
        fn backend_name(&self) -> &'static str {
            "restore-failing-test"
        }

        fn put<'a>(
            &'a self,
            key: &'a BlobKey,
            data: &'a [u8],
        ) -> BoxFuture<'a, BlobResult<BlobMetadata>> {
            self.inner.put(key, data)
        }

        fn put_file<'a>(
            &'a self,
            key: &'a BlobKey,
            source: &'a std::path::Path,
        ) -> BoxFuture<'a, BlobResult<BlobMetadata>> {
            self.inner.put_file(key, source)
        }

        fn get<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, BlobResult<Vec<u8>>> {
            self.inner.get(key)
        }

        fn metadata<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, BlobResult<BlobMetadata>> {
            self.inner.metadata(key)
        }

        fn exists<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, BlobResult<bool>> {
            self.inner.exists(key)
        }

        fn delete<'a>(&'a self, key: &'a BlobKey) -> BoxFuture<'a, BlobResult<bool>> {
            self.inner.delete(key)
        }

        fn list<'a>(
            &'a self,
            prefix: Option<&'a BlobKey>,
        ) -> BoxFuture<'a, BlobResult<Vec<BlobMetadata>>> {
            self.inner.list(prefix)
        }

        fn move_prefix<'a>(
            &'a self,
            source: &'a BlobKey,
            _destination: &'a BlobKey,
        ) -> BoxFuture<'a, BlobResult<bool>> {
            Box::pin(async move {
                Err(BlobStorageError::io(
                    "blob prefix restore",
                    std::path::PathBuf::from(source.as_str()),
                    std::io::Error::other("injected restore failure"),
                ))
            })
        }

        fn local_path(&self, key: &BlobKey) -> Option<std::path::PathBuf> {
            self.inner.local_path(key)
        }
    }

    /// The registry the deletion path is handed, in the only shape there is:
    /// the instance's own blob backend, `_oci_uploads/` under `repo_root`, and
    /// `repo_root` itself as the legacy layout — exactly as `rg_http::run`
    /// builds it.
    fn oci_storage_for(repo_root: &std::path::Path) -> OciStorage {
        OciStorage::from_backend(
            Arc::new(LocalBlobStorage::new(repo_root)),
            repo_root.join("_oci_uploads"),
            Some(repo_root.to_path_buf()),
        )
    }

    async fn setup_db() -> DatabaseConnection {
        let mut options = ConnectOptions::new("sqlite::memory:");
        options.max_connections(1);
        let db = Database::connect(options)
            .await
            .expect("connect in-memory database");
        rg_db::run_migrations(&db).await.expect("run migrations");
        db
    }

    /// One CI job of `repo_id`, with an artifact of its own on the blob
    /// backend. Returns the artifact's key.
    ///
    /// The walk pipeline → stage → job is the shortest one that makes a job id
    /// belong to a repository, and that ownership is the whole subject here:
    /// the artifact key carries the job, so nothing but this chain can say
    /// whose bytes these are.
    async fn seed_job_artifact(
        db: &DatabaseConnection,
        storage: &LocalBlobStorage,
        repo_id: i64,
        payload: &[u8],
    ) -> (BlobKey, i64) {
        let pipeline = rg_db::ops::pipeline_ops::create_pipeline(
            db,
            repo_id,
            "1234567890123456789012345678901234567890",
            "refs/heads/main",
            "manual",
            None,
        )
        .await
        .expect("create pipeline");
        let stage = rg_db::ops::pipeline_ops::create_stage(db, pipeline.id, "test", 0)
            .await
            .expect("create stage");
        let job = rg_db::ops::pipeline_ops::create_job(
            db, stage.id, "unit", "echo ok", None, None, None, None, None, None, false, None, None,
            None,
        )
        .await
        .expect("create job");
        let key = BlobKey::from_segments([
            "artifacts",
            "jobs",
            job.id.to_string().as_str(),
            "0e6c-report.txt",
        ])
        .expect("valid artifact key");
        storage
            .put(&key, payload)
            .await
            .expect("seed artifact blob");
        rg_db::ops::artifact_ops::create_artifact(
            db,
            job.id,
            "report.txt",
            key.as_str(),
            payload.len() as i64,
            None,
            None,
        )
        .await
        .expect("create artifact row");
        let finished_at = chrono::Utc::now().naive_utc();
        rg_db::ops::pipeline_ops::update_job_result(
            db,
            job.id,
            "success",
            Some(0),
            None,
            None,
            Some(finished_at),
        )
        .await
        .expect("settle artifact job");
        rg_db::ops::pipeline_ops::update_stage_status(
            db,
            stage.id,
            "success",
            None,
            Some(finished_at),
        )
        .await
        .expect("settle artifact stage");
        rg_db::ops::pipeline_ops::update_pipeline_status(
            db,
            pipeline.id,
            "success",
            None,
            Some(finished_at),
        )
        .await
        .expect("settle artifact pipeline");
        (key, job.id)
    }

    /// One pushed layer and the manifest that references it, stored the way a
    /// `docker push` leaves them. Returns the layer's backend key.
    ///
    /// Both are content-addressed under `oci/<owner>/<repo>/`, which is what
    /// makes them a deletion problem: the digest is the same for everyone, so
    /// only the namespace in the key says whose bytes these are — and that
    /// namespace is handed straight back when the repository is deleted.
    async fn seed_oci_repository(
        oci_storage: &OciStorage,
        owner: &str,
        name: &str,
        payload: &[u8],
    ) -> BlobKey {
        use sha2::Digest;

        let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(payload)));
        let stored = oci_storage
            .store_blob(owner, name, &digest, payload)
            .await
            .expect("store an OCI layer");
        let manifest = format!(r#"{{"layers":[{{"digest":"{digest}"}}]}}"#);
        let manifest_digest = format!(
            "sha256:{}",
            hex::encode(sha2::Sha256::digest(manifest.as_bytes()))
        );
        oci_storage
            .store_manifest(owner, name, &manifest_digest, manifest.as_bytes())
            .await
            .expect("store an OCI manifest");
        BlobKey::new(stored).expect("the registry returns a valid backend key")
    }

    /// A repository's artifacts live under `artifacts/jobs/<job_id>`, which
    /// names no repository at all. Until the deletion path walked the job
    /// graph, `DELETE` reported a completed removal and left those bytes
    /// behind with no owner and no collector.
    ///
    /// The second repository is what makes the first assertion mean anything:
    /// a deletion that took every artifact directory it could find would pass
    /// a test that only looks at the deleted repository.
    #[tokio::test]
    async fn deleting_a_repository_retires_the_artifacts_of_its_ci_jobs() {
        let db = setup_db().await;
        let owner = user_ops::create_user(
            &db,
            "artifact-delete-owner",
            "artifact-delete@example.invalid",
            "unused",
            "Artifact Delete",
        )
        .await
        .expect("create owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let blob_storage = LocalBlobStorage::new(&repo_root);
        let doomed = create_repo(
            &db,
            owner.id,
            "with-artifacts",
            None,
            false,
            &repo_root,
            None,
        )
        .await
        .expect("create repository");
        let neighbour = create_repo(&db, owner.id, "kept", None, false, &repo_root, None)
            .await
            .expect("create neighbouring repository");
        let (doomed_artifact, _) =
            seed_job_artifact(&db, &blob_storage, doomed.id, b"job output").await;
        let (kept_artifact, _) =
            seed_job_artifact(&db, &blob_storage, neighbour.id, b"other output").await;

        assert_eq!(
            blob_storage
                .get(&doomed_artifact)
                .await
                .expect("the artifact must exist before the deletion is asked to remove it"),
            b"job output"
        );

        delete_repo(
            &db,
            &repo_root,
            &blob_storage,
            &oci_storage_for(&repo_root),
            &doomed,
        )
        .await
        .expect("delete repository");

        assert!(
            matches!(
                blob_storage.get(&doomed_artifact).await,
                Err(BlobStorageError::NotFound(_))
            ),
            "the repository is gone but its CI artifact bytes are still readable at {doomed_artifact}"
        );
        let tombstones =
            BlobKey::from_segments(["_deleted", "repositories", doomed.id.to_string().as_str()])
                .expect("valid tombstone prefix");
        assert!(
            blob_storage
                .list(Some(&tombstones))
                .await
                .expect("inventory tombstones")
                .is_empty(),
            "the artifacts were staged aside but never retired"
        );
        assert_eq!(
            blob_storage
                .get(&kept_artifact)
                .await
                .expect("another repository's artifact must survive this deletion"),
            b"other output"
        );
    }

    /// One published package file of `repo_id` whose row holds an absolute
    /// path instead of a [`BlobKey`] — the shape rows written before the
    /// blob-storage migration still have.
    ///
    /// The file is seeded outside `repo_root` on purpose: that is exactly what
    /// makes it unreachable from the `packages/<owner>/<repo>` prefix, so a
    /// deletion that only moves prefixes leaves it behind.
    async fn seed_legacy_package_file(
        db: &DatabaseConnection,
        repo_id: i64,
        owner_id: i64,
        name: &str,
        storage_path: &std::path::Path,
    ) {
        let registry =
            match rg_db::ops::package_registry_ops::find_by_repo_and_type(db, repo_id, "generic")
                .await
                .expect("look up package registry")
            {
                Some(registry) => registry,
                None => rg_db::ops::package_registry_ops::create(db, repo_id, "generic")
                    .await
                    .expect("create package registry"),
            };
        let package =
            rg_db::ops::package_ops::create(db, registry.id, owner_id, name, None, None, None)
                .await
                .expect("create package");
        let version = rg_db::ops::package_version_ops::create(
            db, package.id, "1.0.0", None, None, None, 0, None, None,
        )
        .await
        .expect("create package version");
        rg_db::ops::package_file_ops::create(
            db,
            version.id,
            "payload.bin",
            0,
            rg_db::ops::package_file_ops::FileDigests::default(),
            &storage_path.to_string_lossy(),
        )
        .await
        .expect("create package file row");
    }

    /// card_3a9cfaf53d62: a `package_files` row written before the blob-storage
    /// migration holds an absolute path, so it sits outside every prefix the
    /// deletion moves — while `PackageStorage` still reads, serves and deletes
    /// through it. The repository deletion has to reach it through the database
    /// and stage it like every other repository-owned path, and a row whose
    /// file is already gone is the end state, not a refusal.
    #[tokio::test]
    async fn deleting_a_repository_retires_legacy_package_files() {
        let db = setup_db().await;
        let owner = user_ops::create_user(
            &db,
            "legacy-package-owner",
            "legacy-package@example.invalid",
            "unused",
            "Legacy Package",
        )
        .await
        .expect("create owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let repo = create_repo(
            &db,
            owner.id,
            "with-legacy-packages",
            None,
            false,
            &repo_root,
            None,
        )
        .await
        .expect("create repository");
        let legacy_root = sandbox.path().join("legacy-packages");
        std::fs::create_dir_all(&legacy_root).expect("create legacy package root");
        let legacy_file = legacy_root.join("payload.bin");
        std::fs::write(&legacy_file, b"pre-migration package bytes")
            .expect("seed legacy package file");
        seed_legacy_package_file(&db, repo.id, owner.id, "demo", &legacy_file).await;
        // A row whose bytes an operator already removed by hand: the requested
        // end state is true for it, so it must not fail the deletion.
        seed_legacy_package_file(
            &db,
            repo.id,
            owner.id,
            "vanished",
            &legacy_root.join("already-gone.bin"),
        )
        .await;

        let blob_storage = LocalBlobStorage::new(&repo_root);
        delete_repo(
            &db,
            &repo_root,
            &blob_storage,
            &oci_storage_for(&repo_root),
            &repo,
        )
        .await
        .expect("delete repository owning legacy package files");

        assert!(
            !legacy_file.exists(),
            "DELETE left a pre-migration package file live at {}",
            legacy_file.display()
        );
        let leftovers: Vec<_> = std::fs::read_dir(&legacy_root)
            .expect("read the legacy package directory")
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "DELETE retired the live path but left the legacy package tombstone: {leftovers:?}"
        );
    }

    /// card_0ea3381a4f91, extended by card_ed203feab041 with the historical
    /// release-asset root: these directories sit under `repo_root`, but outside
    /// every BlobStorage namespace. A successful repository deletion owns all
    /// four and must leave neither their live names nor adjacent tombstones.
    #[tokio::test]
    async fn deleting_a_repository_retires_legacy_lfs_release_cache_and_artifact_directories() {
        let db = setup_db().await;
        let owner = user_ops::create_user(
            &db,
            "filesystem-delete-owner",
            "filesystem-delete@example.invalid",
            "unused",
            "Filesystem Delete",
        )
        .await
        .expect("create owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let repo = create_repo(
            &db,
            owner.id,
            "with-local-storage",
            None,
            false,
            &repo_root,
            None,
        )
        .await
        .expect("create repository");
        let blob_storage = LocalBlobStorage::new(&repo_root);
        let (_, job_id) =
            seed_job_artifact(&db, &blob_storage, repo.id, b"portable artifact").await;
        let directories = [
            crate::lfs::service::lfs_root(
                &repo_root,
                "filesystem-delete-owner",
                "with-local-storage",
            ),
            crate::release::service::legacy_asset_root(
                &repo_root,
                "filesystem-delete-owner",
                "with-local-storage",
            ),
            repo_root.join("_ci_cache").join(repo.id.to_string()),
            repo_root
                .join("_artifacts")
                .join("jobs")
                .join(job_id.to_string()),
        ];
        for (index, directory) in directories.iter().enumerate() {
            std::fs::create_dir_all(directory).expect("create repository-owned directory");
            std::fs::write(
                directory.join(format!("marker-{index}")),
                format!("local payload {index}"),
            )
            .expect("seed repository-owned directory");
        }

        delete_repo(
            &db,
            &repo_root,
            &blob_storage,
            &oci_storage_for(&repo_root),
            &repo,
        )
        .await
        .expect("delete repository with local filesystem storage");

        for directory in directories {
            assert!(
                !directory.exists(),
                "DELETE left repository-owned storage at {}",
                directory.display()
            );
            let file_name = directory
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let tombstones: Vec<_> = std::fs::read_dir(directory.parent().unwrap())
                .expect("read local storage parent")
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| {
                    name.to_string_lossy()
                        .starts_with(&format!("{file_name}.deleted-{}-", repo.id))
                })
                .collect();
            assert!(
                tombstones.is_empty(),
                "DELETE retired the live path but left tombstones beside it: {tombstones:?}"
            );
        }
    }

    /// CI may recreate cache/artifact directories while a job is alive. The
    /// deletion path refuses before its first rename instead of reporting a
    /// completed delete over bytes a runner can still publish concurrently.
    #[tokio::test]
    async fn an_active_pipeline_blocks_repository_storage_staging() {
        let db = setup_db().await;
        let owner = user_ops::create_user(
            &db,
            "active-delete-owner",
            "active-delete@example.invalid",
            "unused",
            "Active Delete",
        )
        .await
        .expect("create owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let repo = create_repo(&db, owner.id, "busy", None, false, &repo_root, None)
            .await
            .expect("create repository");
        rg_db::ops::pipeline_ops::create_pipeline(
            &db,
            repo.id,
            "1234567890123456789012345678901234567890",
            "refs/heads/main",
            "push",
            Some(owner.id),
        )
        .await
        .expect("create active pipeline");
        let bare = repo_root.join("active-delete-owner/busy.git");
        let blob_storage = LocalBlobStorage::new(&repo_root);

        let error = delete_repo(
            &db,
            &repo_root,
            &blob_storage,
            &oci_storage_for(&repo_root),
            &repo,
        )
        .await
        .expect_err("active CI must make repository deletion retryable later");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("1 active CI pipeline"), "{rendered}");
        assert!(rendered.contains("cancel them or wait"), "{rendered}");
        assert!(bare.is_dir(), "the refused delete moved the Git directory");
        assert!(
            find_repo_by_owner_name(&db, "active-delete-owner", "busy")
                .await
                .expect("read repository after refused deletion")
                .is_some(),
            "the refused delete hid the repository row"
        );
    }

    /// A failure in a later plain-filesystem prepare step must restore the
    /// directories already renamed and the Git/blob namespaces staged before
    /// them. ENOTDIR is deterministic even when tests run as root.
    #[tokio::test]
    async fn a_filesystem_staging_failure_restores_git_blobs_and_earlier_directories() {
        let db = setup_db().await;
        let owner = user_ops::create_user(
            &db,
            "filesystem-rollback-owner",
            "filesystem-rollback@example.invalid",
            "unused",
            "Filesystem Rollback",
        )
        .await
        .expect("create owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let repo = create_repo(&db, owner.id, "keep-me", None, false, &repo_root, None)
            .await
            .expect("create repository");
        let bare_marker = repo_root.join("filesystem-rollback-owner/keep-me.git/marker");
        std::fs::write(&bare_marker, b"git survives").expect("seed Git marker");
        let lfs = crate::lfs::service::lfs_root(&repo_root, "filesystem-rollback-owner", "keep-me");
        std::fs::create_dir_all(&lfs).expect("create legacy LFS directory");
        let lfs_marker = lfs.join("marker");
        std::fs::write(&lfs_marker, b"LFS survives").expect("seed LFS marker");
        std::fs::create_dir_all(&repo_root).expect("create repository root");
        std::fs::write(repo_root.join("_ci_cache"), b"not a directory")
            .expect("install deterministic cache-path blocker");
        let blob_storage = LocalBlobStorage::new(&repo_root);
        let blob = BlobKey::new(
            "packages/filesystem-rollback-owner/keep-me/generic/demo/1/objects/one/payload.bin",
        )
        .expect("valid package key");
        blob_storage
            .put(&blob, b"blob survives")
            .await
            .expect("seed package blob");

        let error = delete_repo(
            &db,
            &repo_root,
            &blob_storage,
            &oci_storage_for(&repo_root),
            &repo,
        )
        .await
        .expect_err("the cache path blocker must reject filesystem staging");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("_ci_cache"), "{rendered}");
        assert_eq!(std::fs::read(&bare_marker).unwrap(), b"git survives");
        assert_eq!(std::fs::read(&lfs_marker).unwrap(), b"LFS survives");
        assert_eq!(
            blob_storage.get(&blob).await.expect("blob prefix restored"),
            b"blob survives"
        );
        assert!(
            find_repo_by_owner_name(&db, "filesystem-rollback-owner", "keep-me")
                .await
                .expect("read repository after failed staging")
                .is_some(),
            "the failed prepare hid the repository row"
        );
    }

    /// Registry keys are `oci/<owner>/<repo>/...` and a repository's name is
    /// released the moment its row is soft-deleted, so a re-created
    /// `<owner>/<repo>` lands on exactly its predecessor's physical keys.
    /// `DELETE` reported a completed removal and left them there — not merely
    /// bytes nobody collects, but a trap: `HEAD /v2/{owner}/{repo}/blobs/
    /// {digest}` answers off storage and then demands the `oci_blob` row that
    /// went with the old repository, so the first `docker push` into the
    /// re-created namespace meets a `500` for a layer it never uploaded.
    ///
    /// Uploads in flight leak without any collision at all: the sessions that
    /// name them belong to the deleted repository, so nothing ever comes back
    /// for the directory.
    ///
    /// The second repository is what makes the assertions mean anything — a
    /// deletion that swept the whole registry would pass a test that only
    /// looks at the repository it deleted.
    #[tokio::test]
    async fn deleting_a_repository_retires_its_registry_data_and_uploads_in_flight() {
        let db = setup_db().await;
        let owner = user_ops::create_user(
            &db,
            "oci-delete-owner",
            "oci-delete@example.invalid",
            "unused",
            "Oci Delete",
        )
        .await
        .expect("create owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let blob_storage = LocalBlobStorage::new(&repo_root);
        let oci_storage = oci_storage_for(&repo_root);
        let doomed = create_repo(&db, owner.id, "published", None, false, &repo_root, None)
            .await
            .expect("create repository");
        let neighbour = create_repo(&db, owner.id, "kept", None, false, &repo_root, None)
            .await
            .expect("create neighbouring repository");
        assert_eq!(neighbour.name, "kept");

        let doomed_layer = seed_oci_repository(
            &oci_storage,
            "oci-delete-owner",
            "published",
            b"doomed layer",
        )
        .await;
        let kept_layer =
            seed_oci_repository(&oci_storage, "oci-delete-owner", "kept", b"kept layer").await;
        let (_, doomed_upload) = oci_storage
            .create_upload("oci-delete-owner", "published")
            .await
            .expect("start a chunked upload");
        let (_, kept_upload) = oci_storage
            .create_upload("oci-delete-owner", "kept")
            .await
            .expect("start a neighbouring chunked upload");

        delete_repo(&db, &repo_root, &blob_storage, &oci_storage, &doomed)
            .await
            .expect("delete repository");

        let doomed_namespace =
            BlobKey::from_segments(["oci", "oci-delete-owner", "published"]).expect("valid prefix");
        assert!(
            blob_storage
                .list(Some(&doomed_namespace))
                .await
                .expect("inventory the deleted registry namespace")
                .is_empty(),
            "the repository is gone but its layers and manifests still occupy {doomed_namespace}, \
             which the next repository of that name will be handed"
        );
        assert!(
            matches!(
                blob_storage.get(&doomed_layer).await,
                Err(BlobStorageError::NotFound(_))
            ),
            "the deleted repository's layer is still readable at {doomed_layer}"
        );
        assert!(
            !std::path::Path::new(&doomed_upload).exists(),
            "the deleted repository left an upload in flight behind at {doomed_upload}"
        );
        let tombstones =
            BlobKey::from_segments(["_deleted", "repositories", doomed.id.to_string().as_str()])
                .expect("valid tombstone prefix");
        assert!(
            blob_storage
                .list(Some(&tombstones))
                .await
                .expect("inventory tombstones")
                .is_empty(),
            "the registry data was staged aside but never retired"
        );

        assert_eq!(
            blob_storage
                .get(&kept_layer)
                .await
                .expect("another repository's layer must survive this deletion"),
            b"kept layer"
        );
        assert!(
            std::path::Path::new(&kept_upload).is_file(),
            "another repository's upload in flight was swept away with this deletion: \
             {kept_upload}"
        );
    }

    /// The filesystem move necessarily happens before the database mutation.
    /// If that mutation fails, returning the error without compensation would
    /// leave a live row whose Git data has vanished under a staging name.
    #[tokio::test]
    async fn a_failed_soft_delete_restores_the_repository_directory() {
        let db = setup_db().await;
        let owner = user_ops::create_user(
            &db,
            "delete-rollback-owner",
            "delete-rollback@example.invalid",
            "unused",
            "Delete Rollback",
        )
        .await
        .expect("create owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let repo = create_repo(&db, owner.id, "keep-me", None, false, &repo_root, None)
            .await
            .expect("create repository");
        let bare = repo_root.join("delete-rollback-owner/keep-me.git");
        let marker = bare.join("rollback-marker");
        std::fs::write(&marker, b"must survive").expect("write marker");
        let blob_storage = crate::blob_storage::LocalBlobStorage::new(&repo_root);
        let blob = crate::blob_storage::BlobKey::new(
            "packages/delete-rollback-owner/keep-me/generic/demo/1/objects/one/payload.bin",
        )
        .expect("valid package key");
        blob_storage
            .put(&blob, b"must survive too")
            .await
            .expect("seed package blob");
        // Staged last, restored first: the artifact prefixes are the tail of
        // the staged set, so a rollback that walked it in the wrong order — or
        // skipped the part the database had to name — shows up here.
        let (artifact, job_id) =
            seed_job_artifact(&db, &blob_storage, repo.id, b"and so must this").await;
        let legacy_lfs =
            crate::lfs::service::lfs_root(&repo_root, "delete-rollback-owner", "keep-me");
        let cache = repo_root.join("_ci_cache").join(repo.id.to_string());
        let legacy_artifacts = repo_root
            .join("_artifacts")
            .join("jobs")
            .join(job_id.to_string());
        for (directory, payload) in [
            (&legacy_lfs, b"legacy LFS survives".as_slice()),
            (&cache, b"CI cache survives".as_slice()),
            (&legacy_artifacts, b"legacy artifact survives".as_slice()),
        ] {
            std::fs::create_dir_all(directory).expect("create local rollback directory");
            std::fs::write(directory.join("rollback-marker"), payload)
                .expect("seed local rollback directory");
        }
        // Pre-migration package files are the tail of the filesystem set, so a
        // restore that stops at the directories it could name from `repo_root`
        // leaves this one staged aside while its row is still published.
        let legacy_package_root = sandbox.path().join("legacy-packages");
        std::fs::create_dir_all(&legacy_package_root).expect("create legacy package root");
        let legacy_package = legacy_package_root.join("payload.bin");
        std::fs::write(&legacy_package, b"legacy package survives")
            .expect("seed legacy package file");
        seed_legacy_package_file(&db, repo.id, owner.id, "demo", &legacy_package).await;
        // The registry is staged after every blob prefix, so it is restored
        // first — and it is the only part whose staging touches both a backend
        // key and a plain directory.
        let oci_storage = oci_storage_for(&repo_root);
        let layer = seed_oci_repository(
            &oci_storage,
            "delete-rollback-owner",
            "keep-me",
            b"and this layer",
        )
        .await;
        let upload = oci_storage
            .create_upload("delete-rollback-owner", "keep-me")
            .await
            .expect("start a chunked upload");

        db.execute_unprepared(&format!(
            "CREATE TRIGGER reject_repo_soft_delete \
             BEFORE UPDATE OF deleted_at ON repositories \
             WHEN NEW.id = {} \
             BEGIN SELECT RAISE(ABORT, 'forced soft-delete failure'); END",
            repo.id
        ))
        .await
        .expect("install failure trigger");

        let error = delete_repo(&db, &repo_root, &blob_storage, &oci_storage, &repo)
            .await
            .expect_err("soft-delete trigger must reject the update");
        assert!(
            format!("{error:#}").contains("forced soft-delete failure"),
            "unexpected failure: {error:#}"
        );
        assert_eq!(
            std::fs::read(&marker).expect("repository directory must be restored"),
            b"must survive"
        );
        assert_eq!(
            blob_storage
                .get(&blob)
                .await
                .expect("repository blob prefix must be restored"),
            b"must survive too"
        );
        assert_eq!(
            blob_storage
                .get(&artifact)
                .await
                .expect("the CI artifact prefix must be restored too"),
            b"and so must this"
        );
        for (directory, payload) in [
            (&legacy_lfs, b"legacy LFS survives".as_slice()),
            (&cache, b"CI cache survives".as_slice()),
            (&legacy_artifacts, b"legacy artifact survives".as_slice()),
        ] {
            assert_eq!(
                std::fs::read(directory.join("rollback-marker"))
                    .expect("repository filesystem directory must be restored"),
                payload
            );
        }
        assert_eq!(
            std::fs::read(&legacy_package)
                .expect("the legacy package file must be restored to its published path"),
            b"legacy package survives"
        );
        assert_eq!(
            rg_db::ops::package_file_ops::list_storage_paths_by_repo(&db, repo.id)
                .await
                .expect("read package file rows after rollback"),
            vec![legacy_package.to_string_lossy().into_owned()],
            "the failed deletion changed the rows that name the restored bytes"
        );
        assert_eq!(
            blob_storage
                .get(&layer)
                .await
                .expect("the OCI blob namespace must be restored too"),
            b"and this layer"
        );
        assert!(
            std::path::Path::new(&upload.1).is_file(),
            "the rollback left an upload in flight without the file it is being written to: {}",
            upload.1
        );
        assert!(
            find_repo_by_owner_name(&db, "delete-rollback-owner", "keep-me")
                .await
                .expect("read repository after rollback")
                .is_some(),
            "the failed soft-delete still hid the database row"
        );
        let leftovers: Vec<_> = std::fs::read_dir(bare.parent().unwrap())
            .expect("read namespace directory")
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with("keep-me.git.deleted-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "the rollback restored the live path but left staging directories: {leftovers:?}"
        );
        let tombstones = crate::blob_storage::BlobKey::from_segments([
            "_deleted",
            "repositories",
            repo.id.to_string().as_str(),
        ])
        .expect("valid tombstone prefix");
        assert!(
            blob_storage
                .list(Some(&tombstones))
                .await
                .expect("inventory tombstones")
                .is_empty(),
            "the rollback restored the live blob prefix but left staged objects"
        );
    }

    /// What the shopfront claims: the source's cached `forks_count`.
    async fn cached_forks_count(db: &DatabaseConnection, repo_id: i64) -> i64 {
        repo_ops::find_by_id(db, repo_id)
            .await
            .expect("read the source repository")
            .expect("the source repository exists")
            .forks_count
    }

    /// What it is supposed to equal: the source's live fork rows.
    async fn live_fork_count(db: &DatabaseConnection, repo_id: i64) -> i64 {
        use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
        rg_db::entities::repository::Entity::find()
            .filter(rg_db::entities::repository::Column::OriginRepoId.eq(Some(repo_id)))
            .filter(rg_db::entities::repository::Column::DeletedAt.is_null())
            .count(db)
            .await
            .expect("count the live forks") as i64
    }

    /// One source repository and `forkers.len()` forks of it, each in its own
    /// account — a fork lands under the forker's name, so two forks of the same
    /// source need two accounts. Returns the source and the forks in order.
    async fn seed_source_and_forks(
        db: &DatabaseConnection,
        repo_root: &std::path::Path,
        prefix: &str,
        forkers: &[&str],
    ) -> (
        rg_db::entities::repository::Model,
        Vec<rg_db::entities::repository::Model>,
    ) {
        let source_owner = user_ops::create_user(
            db,
            &format!("{prefix}-source"),
            &format!("{prefix}-source@example.invalid"),
            "unused",
            "Fork Counter Source",
        )
        .await
        .expect("create the source owner");
        let source = create_repo(
            db,
            source_owner.id,
            "forkable",
            None,
            false,
            repo_root,
            None,
        )
        .await
        .expect("create the source repository");

        let mut forks = Vec::new();
        for forker_name in forkers {
            let forker = user_ops::create_user(
                db,
                forker_name,
                &format!("{forker_name}@example.invalid"),
                "unused",
                "Fork Counter Forker",
            )
            .await
            .expect("create a forker");
            let forked = fork_repo(
                db,
                forker.id,
                None,
                None,
                &format!("{prefix}-source"),
                &source,
                &crate::blob_storage::LocalBlobStorage::new(repo_root),
                repo_root,
                &crate::storage_quota::StorageLimits::default(),
            )
            .await
            .expect("fork the source repository");
            forks.push(forked.repo);
        }
        (source, forks)
    }

    /// card_9c09e70c7ed2: `forks_count` is declared to be `COUNT(*)` over the
    /// source's live forks, so deleting a fork is exactly the event that lowers
    /// it. Refreshing the counter only when a fork is *created* left the
    /// shopfront permanently above the rows it claims to count, and nothing
    /// else ever recomputed it — the next fork writes the count it observes,
    /// which by then already excludes the deleted row and would silently repair
    /// a source that happens to gain another fork while leaving every other
    /// source wrong forever.
    ///
    /// The second fork is what makes the assertion mean anything: a refresh
    /// that reset the counter to zero, and one that still counted the deleted
    /// row, would both pass against a single fork.
    #[tokio::test]
    async fn deleting_a_fork_lowers_the_cached_forks_count_of_its_source() {
        let db = setup_db().await;
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let blob_storage = crate::blob_storage::LocalBlobStorage::new(&repo_root);
        let oci_storage = oci_storage_for(&repo_root);
        let (source, forks) = seed_source_and_forks(
            &db,
            &repo_root,
            "forks-delete",
            &["forks-delete-first", "forks-delete-second"],
        )
        .await;
        assert_eq!(
            cached_forks_count(&db, source.id).await,
            2,
            "the fixture did not produce two counted forks"
        );

        delete_repo(&db, &repo_root, &blob_storage, &oci_storage, &forks[0])
            .await
            .expect("delete the first fork");

        let live = live_fork_count(&db, source.id).await;
        assert_eq!(live, 1, "the deleted fork is still counted as a live row");
        assert_eq!(
            cached_forks_count(&db, source.id).await,
            live,
            "the source still advertises the fork it no longer has"
        );
    }

    /// The refresh is aimed by `origin_repo_id`, so a repository that is nobody's
    /// fork has no counter to lower — and must not lower somebody else's.
    #[tokio::test]
    async fn deleting_a_repository_that_is_not_a_fork_leaves_other_counters_alone() {
        let db = setup_db().await;
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let blob_storage = crate::blob_storage::LocalBlobStorage::new(&repo_root);
        let oci_storage = oci_storage_for(&repo_root);
        let (source, _forks) =
            seed_source_and_forks(&db, &repo_root, "plain-delete", &["plain-delete-forker"]).await;
        let bystander = user_ops::create_user(
            &db,
            "plain-delete-bystander",
            "plain-delete-bystander@example.invalid",
            "unused",
            "Plain Delete Bystander",
        )
        .await
        .expect("create the bystander");
        let unrelated = create_repo(
            &db,
            bystander.id,
            "unrelated",
            None,
            false,
            &repo_root,
            None,
        )
        .await
        .expect("create an unrelated repository");

        delete_repo(&db, &repo_root, &blob_storage, &oci_storage, &unrelated)
            .await
            .expect("delete the unrelated repository");

        assert_eq!(
            cached_forks_count(&db, source.id).await,
            live_fork_count(&db, source.id).await,
            "deleting an unrelated repository moved a counter that is not its own"
        );
        assert_eq!(
            cached_forks_count(&db, source.id).await,
            1,
            "the source lost the fork it still has"
        );
    }

    /// The soft-delete has committed by the time the counter is refreshed, so a
    /// failing refresh cannot be turned back into a failed deletion — the row is
    /// gone and no retry reaches it again, because the route resolves only live
    /// repositories.
    ///
    /// What is left is a choice about what to say, and the deletion says it: the
    /// stale counter travels back as the request's error, the same way every
    /// other post-commit repair this function cannot finish does. Swallowing it
    /// would report an invariant that is measurably broken as held.
    #[tokio::test]
    async fn a_forks_count_refresh_that_fails_after_the_soft_delete_is_reported() {
        let db = setup_db().await;
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let blob_storage = crate::blob_storage::LocalBlobStorage::new(&repo_root);
        let oci_storage = oci_storage_for(&repo_root);
        let (source, forks) = seed_source_and_forks(
            &db,
            &repo_root,
            "forks-refresh-fail",
            &["forks-refresh-fail-forker"],
        )
        .await;

        // Installed after the forks exist: the same statement runs when a fork
        // is created, and failing that would test the other half of the pair.
        db.execute_unprepared(&format!(
            "CREATE TRIGGER reject_forks_count_refresh \
             BEFORE UPDATE OF forks_count ON repositories \
             WHEN NEW.id = {} \
             BEGIN SELECT RAISE(ABORT, 'forced forks_count refresh failure'); END",
            source.id
        ))
        .await
        .expect("install the refresh failure trigger");

        let error = delete_repo(&db, &repo_root, &blob_storage, &oci_storage, &forks[0])
            .await
            .expect_err("a refresh that cannot run must not be reported as success");
        let reported = format!("{error:#}");
        assert!(
            reported.contains("forced forks_count refresh failure"),
            "the failure the caller sees is not the one that happened: {reported}"
        );
        assert!(
            reported.contains("could not be refreshed"),
            "the error does not say which invariant is now broken: {reported}"
        );

        assert!(
            find_repo_by_owner_name(&db, "forks-refresh-fail-forker", "forkable")
                .await
                .expect("read the fork after the failed refresh")
                .is_none(),
            "the failed refresh was reported as if the deletion had been rolled back"
        );
        assert_eq!(
            live_fork_count(&db, source.id).await,
            0,
            "the fork survived a deletion that reported only a counter failure"
        );
        assert_eq!(
            cached_forks_count(&db, source.id).await,
            1,
            "the counter repaired itself, so the error above was not the one under test"
        );
    }

    /// A transfer changes the namespace in every read key, not just the Git
    /// directory. Package rows and OCI rows retain portable paths too, so the
    /// test reads them through their production services after the move rather
    /// than only checking that a directory happened to be renamed.
    #[tokio::test]
    async fn transferring_a_repository_keeps_lfs_packages_and_oci_readable_and_frees_the_old_name()
    {
        use sha2::Digest;

        let db = setup_db().await;
        let source_owner = user_ops::create_user(
            &db,
            "transfer-source",
            "transfer-source@example.invalid",
            "unused",
            "Transfer Source",
        )
        .await
        .expect("create source owner");
        let destination_owner = user_ops::create_user(
            &db,
            "transfer-destination",
            "transfer-destination@example.invalid",
            "unused",
            "Transfer Destination",
        )
        .await
        .expect("create destination owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let storage: Arc<dyn BlobStorage> = Arc::new(LocalBlobStorage::new(&repo_root));
        let oci_storage = OciStorage::from_backend(
            storage.clone(),
            repo_root.join("_oci_uploads"),
            Some(repo_root.clone()),
        );
        let repository = create_repo(
            &db,
            source_owner.id,
            "portable",
            None,
            false,
            &repo_root,
            None,
        )
        .await
        .expect("create repository");
        let git_marker = repo_root.join("transfer-source/portable.git/transfer-marker");
        std::fs::write(&git_marker, b"git bytes").expect("seed bare repository");

        let lfs_payload = b"LFS bytes follow the repository";
        let oid = hex::encode(sha2::Sha256::digest(lfs_payload));
        let old_lfs =
            crate::lfs::service::lfs_object_key("transfer-source", "portable", &oid, false)
                .expect("valid LFS key");
        storage
            .put(&old_lfs, lfs_payload)
            .await
            .expect("seed LFS object");

        let package_storage =
            crate::package_registry::PackageStorage::from_backend(storage.clone());
        crate::package_registry::service::publish(
            &db,
            &package_storage,
            &repo_root,
            crate::package_registry::PublishInfo {
                repo_id: repository.id,
                package_type: "generic".to_string(),
                name: "widget".to_string(),
                version: "1.0.0".to_string(),
                semver: Some("1.0.0".to_string()),
                metadata: None,
                description: None,
                homepage: None,
                repository_url: None,
                npm_dist_tag: None,
                author_id: source_owner.id,
                files: vec![(
                    "widget.bin".to_string(),
                    crate::package_registry::PackageArtifact::from_bytes(b"package bytes".to_vec()),
                )],
            },
            &crate::storage_quota::StorageLimits::default(),
        )
        .await
        .expect("publish package before transfer");

        let oci_payload = b"OCI layer follows the repository";
        let digest = format!("sha256:{}", hex::encode(sha2::Sha256::digest(oci_payload)));
        let old_oci_path = oci_storage
            .store_blob("transfer-source", "portable", &digest, oci_payload)
            .await
            .expect("store OCI layer");
        let oci_repo = rg_db::ops::oci_ops::find_or_create_repo(
            &db,
            repository.id,
            "transfer-source/portable",
            source_owner.id,
        )
        .await
        .expect("create OCI metadata");
        rg_db::ops::oci_ops::insert_blob(
            &db,
            oci_repo.id,
            &digest,
            "application/vnd.oci.image.layer.v1.tar",
            oci_payload.len() as i64,
            &old_oci_path,
        )
        .await
        .expect("record OCI layer");
        let (upload_id, old_upload) = oci_storage
            .create_upload("transfer-source", "portable")
            .await
            .expect("start an OCI upload");

        transfer_repo(
            &db,
            repository.id,
            source_owner.id,
            "transfer-source",
            "portable",
            "transfer-destination",
            &repo_root,
            storage.as_ref(),
            &oci_storage,
            &crate::audit::AuditEvent::of_a_test(),
        )
        .await
        .expect("transfer repository");

        assert_eq!(
            std::fs::read(repo_root.join("transfer-destination/portable.git/transfer-marker"))
                .expect("Git directory moved"),
            b"git bytes"
        );
        assert!(
            !git_marker.exists(),
            "old Git directory still owns the marker"
        );

        let lfs = crate::lfs::service::read_object_source(
            storage.as_ref(),
            &crate::lfs::service::lfs_root(&repo_root, "transfer-destination", "portable"),
            "transfer-destination",
            "portable",
            &oid,
        )
        .await
        .expect("read LFS object at destination");
        let lfs_bytes = match lfs {
            crate::lfs::service::LfsObjectSource::Local { path, .. } => {
                std::fs::read(path).expect("read local LFS object")
            }
            crate::lfs::service::LfsObjectSource::Bytes { data, .. } => data,
        };
        assert_eq!(lfs_bytes, lfs_payload);

        let package = crate::package_registry::service::download_file(
            &db,
            &package_storage,
            repository.id,
            "generic",
            "widget",
            "1.0.0".into(),
            "widget.bin",
        )
        .await
        .expect("read package at destination");
        let package_bytes = match package.source {
            crate::package_registry::storage::PackageFileSource::LocalFile { path, .. } => {
                tokio::fs::read(path)
                    .await
                    .expect("read local package file")
            }
            crate::package_registry::storage::PackageFileSource::Buffered(data) => data,
        };
        assert_eq!(package_bytes, b"package bytes");

        assert_eq!(
            oci_storage
                .read_blob("transfer-destination", "portable", &digest)
                .await
                .expect("read OCI layer at destination"),
            oci_payload
        );
        let moved_oci_repo = rg_db::ops::oci_ops::find_repo_by_id(&db, repository.id)
            .await
            .expect("read OCI repository")
            .expect("OCI repository survives transfer");
        assert_eq!(moved_oci_repo.namespace, "transfer-destination/portable");
        assert_eq!(moved_oci_repo.owner_id, destination_owner.id);
        let moved_blob = rg_db::ops::oci_ops::find_blob(&db, moved_oci_repo.id, &digest)
            .await
            .expect("read OCI blob")
            .expect("OCI blob row survives transfer");
        assert!(
            moved_blob
                .storage_path
                .starts_with("oci/transfer-destination/portable/"),
            "OCI metadata still names the source path: {}",
            moved_blob.storage_path
        );
        let new_upload = repo_root
            .join("_oci_uploads/oci-uploads/transfer-destination/portable")
            .join(&upload_id)
            .join("data");
        assert!(
            new_upload.is_file(),
            "OCI upload did not move to destination"
        );
        assert!(
            !std::path::Path::new(&old_upload).exists(),
            "old OCI upload still occupies source namespace"
        );

        create_repo(
            &db,
            source_owner.id,
            "portable",
            None,
            false,
            &repo_root,
            None,
        )
        .await
        .expect("the old owner may create a repository with the released name");
        assert!(
            !storage.exists(&old_lfs).await.expect("probe old LFS key"),
            "the replacement repository inherited the transferred LFS object"
        );
        let old_package_prefix =
            BlobKey::from_segments(["packages", "transfer-source", "portable"])
                .expect("valid source package prefix");
        assert!(
            storage
                .list(Some(&old_package_prefix))
                .await
                .expect("inventory old package namespace")
                .is_empty(),
            "the replacement repository inherited the transferred package bytes"
        );
        assert!(
            !oci_storage
                .blob_exists("transfer-source", "portable", &digest)
                .await
                .expect("probe old OCI key"),
            "the replacement repository inherited the transferred OCI layer"
        );
    }

    /// `move_prefix` is the storage prepare boundary. A backend that refuses it
    /// must leave both the database owner and the Git directory at the source;
    /// returning success here would detach every later LFS/package/OCI read.
    #[tokio::test]
    async fn a_storage_transfer_failure_keeps_the_repository_at_its_source_owner() {
        let db = setup_db().await;
        let source_owner = user_ops::create_user(
            &db,
            "transfer-failure-source",
            "transfer-failure-source@example.invalid",
            "unused",
            "Transfer Failure Source",
        )
        .await
        .expect("create source owner");
        let _destination_owner = user_ops::create_user(
            &db,
            "transfer-failure-destination",
            "transfer-failure-destination@example.invalid",
            "unused",
            "Transfer Failure Destination",
        )
        .await
        .expect("create destination owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let storage = Arc::new(RestoreFailingStorage {
            inner: LocalBlobStorage::new(&repo_root),
        });
        let oci_storage = OciStorage::from_backend(
            storage.clone(),
            repo_root.join("_oci_uploads"),
            Some(repo_root.clone()),
        );
        let repository = create_repo(
            &db,
            source_owner.id,
            "must-stay",
            None,
            false,
            &repo_root,
            None,
        )
        .await
        .expect("create repository");
        let marker = repo_root.join("transfer-failure-source/must-stay.git/marker");
        std::fs::write(&marker, b"must remain at source").expect("seed Git marker");

        let error = transfer_repo(
            &db,
            repository.id,
            source_owner.id,
            "transfer-failure-source",
            "must-stay",
            "transfer-failure-destination",
            &repo_root,
            storage.as_ref(),
            &oci_storage,
            &crate::audit::AuditEvent::of_a_test(),
        )
        .await
        .expect_err("the injected prefix-move failure must reject the transfer");
        assert!(
            format!("{error:#}").contains("failed to move repository blob prefix"),
            "unexpected storage failure: {error:#}"
        );
        assert_eq!(
            std::fs::read(&marker).expect("Git directory restored to source"),
            b"must remain at source"
        );
        assert!(
            !repo_root
                .join("transfer-failure-destination/must-stay.git")
                .exists(),
            "the rejected transfer left Git under the destination owner"
        );
        assert!(
            find_repo_by_owner_name(&db, "transfer-failure-source", "must-stay")
                .await
                .expect("read source repository")
                .is_some(),
            "the rejected transfer rewrote the source owner in the database"
        );
        assert!(
            find_repo_by_owner_name(&db, "transfer-failure-destination", "must-stay")
                .await
                .expect("read destination repository")
                .is_none(),
            "the rejected transfer created a destination-owned row"
        );
    }

    /// The directory of a repository that is being created is empty at first, and has no
    /// row yet.
    #[tokio::test]
    async fn a_transfer_to_an_occupied_path_moves_nothing() {
        let db = setup_db().await;
        let mut owners = Vec::new();
        for name in ["occupied-source", "occupied-destination"] {
            let email = format!("{name}@example.invalid");
            let owner = user_ops::create_user(&db, name, &email, "unused", name).await;
            owners.push(owner.expect("create an owner").id);
        }
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let storage = Arc::new(LocalBlobStorage::new(&repo_root));
        let oci_storage = OciStorage::from_backend(
            storage.clone(),
            repo_root.join("_oci_uploads"),
            Some(repo_root.clone()),
        );
        let repository = create_repo(&db, owners[0], "app", None, false, &repo_root, None)
            .await
            .expect("create repository");
        let marker = repo_root.join("occupied-source/app.git/marker");
        std::fs::write(&marker, b"ours").expect("seed Git marker");
        let occupied = repo_root.join("occupied-destination/app.git");
        std::fs::create_dir_all(&occupied).expect("occupy the destination");
        let made = DirectoryId::of(&occupied).expect("look at the occupant");

        let audit = crate::audit::AuditEvent::of_a_test();
        let transfer = || {
            transfer_repo(
                &db,
                repository.id,
                owners[0],
                "occupied-source",
                "app",
                "occupied-destination",
                &repo_root,
                storage.as_ref(),
                &oci_storage,
                &audit,
            )
        };
        let error = transfer().await.expect_err("the path is occupied");
        assert!(error.is::<crate::error::Conflict>(), "{error:#}");
        assert!(marker.is_file());
        assert_eq!(DirectoryId::of(&occupied).expect("the occupant"), made);
        assert!(find_repo_by_owner_name(&db, "occupied-source", "app")
            .await
            .expect("read the repository")
            .is_some());
        assert!(crate::deletion_recovery::journalled_deletion_ids(
            &crate::deletion_recovery::journal_at(&repo_root)
        )
        .await
        .expect("read the recovery journal")
        .is_empty());

        std::fs::remove_dir(&occupied).expect("free the destination");
        transfer().await.expect("nothing holds the transfer now");
        assert!(occupied.join("marker").is_file());
    }

    /// A path that is occupied before the fork gets there belongs to somebody
    /// else: a creation or another fork of the same source that has its bytes
    /// down and its row still to insert. `git clone` refuses the path, and the
    /// rollback of the refused fork must not take the winner's directory along.
    #[tokio::test]
    async fn a_fork_refused_an_occupied_path_leaves_that_directory_alone() {
        let db = setup_db().await;
        let source = user_ops::create_user(
            &db,
            "fork-occupied-source",
            "fork-occupied-source@example.invalid",
            "unused",
            "Fork Occupied Source",
        )
        .await
        .expect("create source owner");
        let forker = user_ops::create_user(
            &db,
            "fork-occupied-forker",
            "fork-occupied-forker@example.invalid",
            "unused",
            "Fork Occupied Forker",
        )
        .await
        .expect("create forker");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let upstream = create_repo(&db, source.id, "forkable", None, false, &repo_root, None)
            .await
            .expect("create the upstream repository");
        let occupied = repo_root.join("fork-occupied-forker/forkable.git");
        std::fs::create_dir_all(&occupied).expect("occupy the fork path");
        std::fs::write(occupied.join("HEAD"), b"ref: refs/heads/main\n").expect("occupant");

        let error = fork_repo(
            &db,
            forker.id,
            None,
            None,
            "fork-occupied-source",
            &upstream,
            &crate::blob_storage::LocalBlobStorage::new(&repo_root),
            &repo_root,
            &crate::storage_quota::StorageLimits::default(),
        )
        .await
        .map(|forked| forked.repo.id)
        .expect_err("a fork cannot take an occupied path");

        assert!(
            occupied.join("HEAD").is_file(),
            "the refused fork removed a directory it never claimed: {error:#}"
        );
        assert!(
            error
                .chain()
                .any(|cause| cause.is::<crate::error::Conflict>()),
            "an occupied path is a state conflict, not a server fault: {error:#}"
        );
        assert!(
            crate::deletion_recovery::journalled_deletion_ids(
                &crate::deletion_recovery::journal_at(&repo_root)
            )
            .await
            .expect("read the recovery journal")
            .is_empty(),
            "a fork that claimed nothing left an entry that names somebody else's directory"
        );
    }

    /// The third entrance, and the same rule. A fork's row commits into the
    /// forker's own account, which an admin can be deleting: the claim closes
    /// the doors, but a request already past them still has to undo itself.
    #[tokio::test]
    async fn a_fork_that_commits_after_the_account_is_claimed_undoes_itself() {
        let db = setup_db().await;
        let source = user_ops::create_user(
            &db,
            "fork-claim-source",
            "fork-claim-source@example.invalid",
            "unused",
            "Fork Claim Source",
        )
        .await
        .expect("create source owner");
        let forker = user_ops::create_user(
            &db,
            "fork-claim-forker",
            "fork-claim-forker@example.invalid",
            "unused",
            "Fork Claim Forker",
        )
        .await
        .expect("create forker");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let upstream = create_repo(&db, source.id, "forkable", None, false, &repo_root, None)
            .await
            .expect("create the upstream repository");

        // Landed on the forker's own statement, which is the only interleaving
        // the doors cannot produce: after the fork was admitted, before its own
        // post-commit read.
        db.execute_unprepared(&format!(
            "CREATE TRIGGER claim_forker_on_insert \
             AFTER INSERT ON repositories \
             WHEN NEW.owner_id = {} \
             BEGIN UPDATE users SET deleted_at = NEW.updated_at WHERE id = {}; END",
            forker.id, forker.id
        ))
        .await
        .expect("install the forker claim trigger");

        let error = fork_repo(
            &db,
            forker.id,
            None,
            None,
            "fork-claim-source",
            &upstream,
            &crate::blob_storage::LocalBlobStorage::new(&repo_root),
            &repo_root,
            &crate::storage_quota::StorageLimits::default(),
        )
        .await
        .map(|forked| forked.repo.id)
        .expect_err("a fork into an account being deleted must not stand");
        assert!(
            format!("{error:#}").contains("being deleted"),
            "the refusal does not say the account is going away: {error:#}"
        );
        assert!(
            repo_ops::list_active_by_owner_id(&db, forker.id)
                .await
                .expect("inventory the forker's repositories")
                .is_empty(),
            "the losing fork left a live repository row in a retiring account"
        );
        assert!(
            !repo_root.join("fork-claim-forker/forkable.git").exists(),
            "the losing fork left its bare clone behind"
        );
    }

    /// The organization marker is an independent half of the destination. The
    /// account behind `owner_id` can stay live while the organization itself is
    /// being retired, so checking only the forker account would publish a row
    /// and clone after the organization's final inventory pass.
    #[tokio::test]
    async fn a_fork_that_commits_after_the_organization_is_claimed_undoes_itself() {
        let db = setup_db().await;
        let source = user_ops::create_user(
            &db,
            "fork-org-claim-source",
            "fork-org-claim-source@example.invalid",
            "unused",
            "Fork Org Claim Source",
        )
        .await
        .expect("create source owner");
        let forker = user_ops::create_user(
            &db,
            "fork-org-claim-forker",
            "fork-org-claim-forker@example.invalid",
            "unused",
            "Fork Org Claim Forker",
        )
        .await
        .expect("create forker");
        let destination = crate::org::create_org(
            &db,
            crate::user::service::LdapDirectories {
                encryption_key: "test-encryption-key",
                transport_policy: &Default::default(),
            },
            "fork-org-claim-target",
            None,
            None,
            forker.id,
            "public",
        )
        .await
        .expect("create destination organization");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let upstream = create_repo(&db, source.id, "forkable", None, false, &repo_root, None)
            .await
            .expect("create the upstream repository");

        db.execute_unprepared(&format!(
            "CREATE TRIGGER claim_fork_org_on_insert \
             AFTER INSERT ON repositories \
             WHEN NEW.origin_repo_id IS NOT NULL AND NEW.org_id = {} \
             BEGIN UPDATE organizations SET deleted_at = NEW.updated_at WHERE id = {}; END",
            destination.id, destination.id
        ))
        .await
        .expect("install the organization claim trigger");

        let error = fork_repo(
            &db,
            forker.id,
            Some(destination.id),
            Some(&destination.name),
            "fork-org-claim-source",
            &upstream,
            &crate::blob_storage::LocalBlobStorage::new(&repo_root),
            &repo_root,
            &crate::storage_quota::StorageLimits::default(),
        )
        .await
        .map(|forked| forked.repo.id)
        .expect_err("a fork into an organization being deleted must not stand");
        assert!(
            format!("{error:#}").contains("organization 'fork-org-claim-target' is being deleted"),
            "the refusal does not name the retiring organization: {error:#}"
        );
        assert!(
            repo_ops::list_active_by_owner_id(&db, forker.id)
                .await
                .expect("inventory the forker's repositories")
                .is_empty(),
            "the losing fork left a live repository row in the retiring organization"
        );
        assert!(
            !repo_root
                .join("fork-org-claim-target/forkable.git")
                .exists(),
            "the losing fork left its organization bare clone behind"
        );
    }

    /// card_9323f8041cef, card_0213f024e077: a transfer is the second entrance
    /// into a namespace, and `resolve_owner` only guards its doorway. The final
    /// admission decision has to share the `transfer_owner` transaction with
    /// the ownership update: a check after commit can race the deleter that is
    /// now entitled to retire the moved row and then try to restore bytes the
    /// deleter already consumed.
    ///
    /// The claim is landed by a trigger on the very statement `transfer_owner`
    /// runs, which is exactly the interleaving that cannot be produced from
    /// outside: after the destination resolved, on the transfer's own update.
    /// The guarded DB transaction must see the marker and roll that update back
    /// before the service returns every storage domain to the source.
    /// `NEW.updated_at` is copied rather than a literal written, so the marker
    /// carries the same timestamp encoding sea-orm itself writes and the row
    /// stays readable.
    #[tokio::test]
    async fn a_transfer_that_commits_after_the_destination_is_claimed_moves_back() {
        for destination_is_an_organization in [false, true] {
            let db = setup_db().await;
            let source = user_ops::create_user(
                &db,
                "transfer-claim-source",
                "transfer-claim-source@example.invalid",
                "unused",
                "Transfer Claim Source",
            )
            .await
            .expect("create source owner");
            let destination_owner = user_ops::create_user(
                &db,
                "transfer-claim-destination",
                "transfer-claim-destination@example.invalid",
                "unused",
                "Transfer Claim Destination",
            )
            .await
            .expect("create destination owner");
            let sandbox = tempfile::tempdir().expect("create repository root");
            let repo_root = sandbox.path().join("repos");
            let blob_storage = LocalBlobStorage::new(&repo_root);
            let oci_storage = oci_storage_for(&repo_root);

            let (destination_name, claim_statement) = if destination_is_an_organization {
                let org = crate::org::create_org(
                    &db,
                    crate::user::service::LdapDirectories {
                        encryption_key: "test-encryption-key",
                        transport_policy: &Default::default(),
                    },
                    "transfer-claim-org",
                    None,
                    None,
                    destination_owner.id,
                    "public",
                )
                .await
                .expect("create destination organization");
                (
                    org.name.clone(),
                    format!(
                        "UPDATE organizations SET deleted_at = NEW.updated_at WHERE id = {}",
                        org.id
                    ),
                )
            } else {
                (
                    destination_owner.username.clone(),
                    format!(
                        "UPDATE users SET deleted_at = NEW.updated_at WHERE id = {}",
                        destination_owner.id
                    ),
                )
            };

            let repo = create_repo(&db, source.id, "contested", None, false, &repo_root, None)
                .await
                .expect("create repository");
            let marker = repo_root.join("transfer-claim-source/contested.git/marker");
            std::fs::write(&marker, b"must return to source").expect("seed Git marker");
            let source_blob = BlobKey::from_segments([
                "packages",
                "transfer-claim-source",
                "contested",
                "generic",
                "demo",
                "1",
                "payload.bin",
            ])
            .expect("valid package key");
            blob_storage
                .put(&source_blob, b"must return too")
                .await
                .expect("seed package blob");

            db.execute_unprepared(&format!(
                "CREATE TRIGGER claim_destination_on_transfer \
                 AFTER UPDATE OF owner_id ON repositories \
                 WHEN NEW.id = {} \
                 BEGIN {claim_statement}; END",
                repo.id
            ))
            .await
            .expect("install the destination claim trigger");

            let error = transfer_repo(
                &db,
                repo.id,
                source.id,
                "transfer-claim-source",
                "contested",
                &destination_name,
                &repo_root,
                &blob_storage,
                &oci_storage,
                &crate::audit::AuditEvent::of_a_test(),
            )
            .await
            .expect_err("a transfer into a namespace being deleted must not stand");
            assert!(
                format!("{error:#}").contains("being deleted"),
                "the refusal does not say the destination is going away: {error:#}"
            );

            let row = repo_ops::find_by_id(&db, repo.id)
                .await
                .expect("read the repository row")
                .expect("the refused transfer destroyed the repository row");
            assert_eq!(
                (row.owner_id, row.org_id),
                (source.id, None),
                "the refused transfer left the row in the namespace that is being deleted \
                 (destination_is_an_organization = {destination_is_an_organization})"
            );
            assert_eq!(
                std::fs::read(&marker).expect("the Git tree must return to the source"),
                b"must return to source"
            );
            assert!(
                !repo_root
                    .join(format!("{destination_name}/contested.git"))
                    .exists(),
                "the refused transfer left Git under the destination"
            );
            assert_eq!(
                blob_storage
                    .get(&source_blob)
                    .await
                    .expect("the package prefix must return to the source"),
                b"must return too"
            );
        }
    }

    // ── card_507ff03ec043: the source end of the same boundary ──────────────
    //
    // The destination is guarded by an admission inside the ownership
    // transaction, and it can be: the row is what enters the destination
    // namespace, and the row and that check share a transaction. The source
    // cannot be guarded that way. A transfer's bytes leave the source *before*
    // the transaction opens, so between the first rename and the commit the
    // storage is at the destination while the row still names the source — and
    // the deletion of the source account or organization walks exactly that row,
    // finds `<source>/<repo>.git` missing, and `delete_repo` is documented to
    // read a missing directory as the end state it was asked for.
    //
    // Nothing the deleter can read tells it apart from storage that was already
    // gone, so the transfer says so out loud: one lease row per repository being
    // moved, taken before the first byte moves and released after the commit.
    // What follows pins both orders, for a personal and an organization source,
    // over all four storage domains a transfer moves.

    /// Everything a transfer moves, seeded at `namespace` and asserted as a set.
    ///
    /// Git alone would pass while blob prefixes, the two legacy directories and
    /// the OCI namespace were silently consumed by the losing side — those are
    /// four independent moves in `move_repository_storage_and_commit`, and a
    /// boundary that holds for one of them says nothing about the rest.
    struct SeededStorage {
        git_marker: std::path::PathBuf,
        package_blob: BlobKey,
        lfs_marker: std::path::PathBuf,
        release_marker: std::path::PathBuf,
        oci_layer: BlobKey,
    }

    impl SeededStorage {
        async fn seed(
            repo_root: &std::path::Path,
            blob_storage: &LocalBlobStorage,
            oci_storage: &OciStorage,
            namespace: &str,
            repo_name: &str,
        ) -> Self {
            let git_marker = repo_root.join(format!("{namespace}/{repo_name}.git/marker"));
            std::fs::write(&git_marker, b"git stays with the source").expect("seed Git marker");

            let package_blob = BlobKey::from_segments([
                "packages",
                namespace,
                repo_name,
                "generic",
                "demo",
                "1",
                "payload.bin",
            ])
            .expect("valid package key");
            blob_storage
                .put(&package_blob, b"packages stay with the source")
                .await
                .expect("seed package blob");

            let lfs_root = crate::lfs::service::lfs_root(repo_root, namespace, repo_name);
            std::fs::create_dir_all(&lfs_root).expect("seed legacy LFS directory");
            let lfs_marker = lfs_root.join("marker");
            std::fs::write(&lfs_marker, b"legacy LFS stays with the source")
                .expect("seed legacy LFS marker");

            let release_root =
                crate::release::service::legacy_asset_root(repo_root, namespace, repo_name);
            std::fs::create_dir_all(&release_root).expect("seed legacy release directory");
            let release_marker = release_root.join("marker");
            std::fs::write(&release_marker, b"legacy releases stay with the source")
                .expect("seed legacy release marker");

            let oci_layer = seed_oci_repository(
                oci_storage,
                namespace,
                repo_name,
                b"oci stays with the source",
            )
            .await;

            Self {
                git_marker,
                package_blob,
                lfs_marker,
                release_marker,
                oci_layer,
            }
        }

        /// Assert every seeded namespace is still readable where it was seeded.
        async fn assert_all_present(&self, blob_storage: &LocalBlobStorage, context: &str) {
            assert!(
                self.git_marker.exists(),
                "{context}: the Git tree left the source namespace"
            );
            assert!(
                blob_storage
                    .exists(&self.package_blob)
                    .await
                    .expect("probe the package prefix"),
                "{context}: the package prefix left the source namespace"
            );
            assert!(
                self.lfs_marker.exists(),
                "{context}: the legacy LFS directory left the source namespace"
            );
            assert!(
                self.release_marker.exists(),
                "{context}: the legacy release directory left the source namespace"
            );
            assert!(
                blob_storage
                    .exists(&self.oci_layer)
                    .await
                    .expect("probe the OCI layer"),
                "{context}: the OCI namespace left the source namespace"
            );
        }
    }

    /// Take the transfer lease the way `transfer_repo` takes it, and no other
    /// way: a test that inserted the row by hand would prove the deleter reads
    /// *a* row, not that the transfer protocol produces the one it reads.
    async fn hold_transfer_lease(
        db: &DatabaseConnection,
        repo: &rg_db::entities::repository::Model,
        source: &str,
        destination: &str,
    ) -> String {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let bid = repo_ops::bid_for_transfer_lease(
            db,
            repo.id,
            repo.owner_id,
            repo.org_id,
            source,
            destination,
            &token,
            Utc::now() - repo_ops::TRANSFER_LEASE_STALE_AFTER,
        )
        .await
        .expect("bid for the transfer lease");
        assert_eq!(
            bid,
            repo_ops::TransferLeaseBid::Granted,
            "the first bid on an untouched repository must win"
        );
        token
    }

    /// The deletion of the source account must not walk a repository whose
    /// storage a transfer is moving right now. Before the lease it read the
    /// already-emptied source paths as "the end state you asked for", soft-deleted
    /// the row, and left the transfer free to return the bytes to a namespace with
    /// nothing naming them.
    #[tokio::test]
    async fn a_source_account_deletion_refuses_a_repository_being_transferred() {
        let db = setup_db().await;
        let source = user_ops::create_user(
            &db,
            "lease-source",
            "lease-source@example.invalid",
            "unused",
            "Lease Source",
        )
        .await
        .expect("create source owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let blob_storage = LocalBlobStorage::new(&repo_root);
        let oci_storage = oci_storage_for(&repo_root);

        let repo = create_repo(&db, source.id, "moving", None, false, &repo_root, None)
            .await
            .expect("create repository");
        let seeded = SeededStorage::seed(
            &repo_root,
            &blob_storage,
            &oci_storage,
            "lease-source",
            "moving",
        )
        .await;

        let _token = hold_transfer_lease(&db, &repo, "lease-source", "elsewhere").await;

        let refused = crate::user::service::delete_user(
            &db,
            None,
            &repo_root,
            &crate::blob_storage::shared_for_a_test(&repo_root),
            &oci_storage,
            source.id,
            &crate::audit::AuditEvent::of_a_test(),
        )
        .await
        .expect_err("an account deletion consumed a repository being transferred");
        assert!(
            format!("{refused:#}").contains("being transferred"),
            "the refusal does not say a transfer is in flight: {refused:#}"
        );

        seeded
            .assert_all_present(&blob_storage, "the refused account deletion")
            .await;
        let row = repo_ops::find_by_id(&db, repo.id)
            .await
            .expect("read the repository row")
            .expect("the refused deletion destroyed the repository row");
        assert!(
            row.deleted_at.is_none(),
            "the refused deletion soft-deleted a repository whose storage was in flight"
        );
        // And the account is retryable rather than stuck behind its own claim.
        assert!(
            user_ops::user_namespace_is_open(&db, source.id)
                .await
                .expect("read the account retirement state"),
            "the refused deletion left the account claimed and unable to retry"
        );
    }

    /// The same rule with the other source namespace. An organization deletion
    /// reaches its repositories through `org_id`, so it needs its own proof.
    #[tokio::test]
    async fn a_source_organization_deletion_refuses_a_repository_being_transferred() {
        let db = setup_db().await;
        let owner = user_ops::create_user(
            &db,
            "lease-org-owner",
            "lease-org-owner@example.invalid",
            "unused",
            "Lease Org Owner",
        )
        .await
        .expect("create organization owner");
        let org = crate::org::create_org(
            &db,
            crate::user::service::LdapDirectories {
                encryption_key: "test-encryption-key",
                transport_policy: &Default::default(),
            },
            "lease-org",
            None,
            None,
            owner.id,
            "public",
        )
        .await
        .expect("create source organization");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let blob_storage = LocalBlobStorage::new(&repo_root);
        let oci_storage = oci_storage_for(&repo_root);

        let repo = create_repo(
            &db,
            owner.id,
            "moving",
            None,
            false,
            &repo_root,
            Some(org.id),
        )
        .await
        .expect("create organization repository");
        let seeded = SeededStorage::seed(
            &repo_root,
            &blob_storage,
            &oci_storage,
            "lease-org",
            "moving",
        )
        .await;

        let _token = hold_transfer_lease(&db, &repo, "lease-org", "elsewhere").await;

        let refused = crate::org::delete_org(
            &db,
            &repo_root,
            &blob_storage,
            &oci_storage,
            org.id,
            crate::org::OrgDeleteActor::Owner(owner.id),
            &crate::audit::AuditEvent::of_a_test(),
        )
        .await
        .expect_err("an organization deletion consumed a repository being transferred");
        assert!(
            format!("{refused:#}").contains("being transferred"),
            "the refusal does not say a transfer is in flight: {refused:#}"
        );

        seeded
            .assert_all_present(&blob_storage, "the refused organization deletion")
            .await;
        assert!(
            rg_db::ops::org_ops::get_org(&db, org.id)
                .await
                .expect("read the organization")
                .is_some(),
            "the refused deletion removed the organization row"
        );
        assert!(
            rg_db::ops::org_ops::org_is_active(&db, org.id)
                .await
                .expect("read the organization retirement state"),
            "the refused deletion left the organization claimed and unable to retry"
        );
    }

    /// The other order, and the cheap one: the retirement claim landed first, so
    /// the transfer has to refuse before it moves a single byte rather than move
    /// everything and put it back.
    #[tokio::test]
    async fn a_transfer_refuses_a_source_namespace_that_is_already_being_retired() {
        for source_is_an_organization in [false, true] {
            let db = setup_db().await;
            let source_owner = user_ops::create_user(
                &db,
                "claimed-source-owner",
                "claimed-source-owner@example.invalid",
                "unused",
                "Claimed Source Owner",
            )
            .await
            .expect("create source owner");
            let destination = user_ops::create_user(
                &db,
                "claimed-source-destination",
                "claimed-source-destination@example.invalid",
                "unused",
                "Claimed Source Destination",
            )
            .await
            .expect("create destination owner");
            let sandbox = tempfile::tempdir().expect("create repository root");
            let repo_root = sandbox.path().join("repos");
            let blob_storage = LocalBlobStorage::new(&repo_root);
            let oci_storage = oci_storage_for(&repo_root);

            let (source_namespace, org_id) = if source_is_an_organization {
                let org = crate::org::create_org(
                    &db,
                    crate::user::service::LdapDirectories {
                        encryption_key: "test-encryption-key",
                        transport_policy: &Default::default(),
                    },
                    "claimed-source-org",
                    None,
                    None,
                    source_owner.id,
                    "public",
                )
                .await
                .expect("create source organization");
                (org.name.clone(), Some(org.id))
            } else {
                (source_owner.username.clone(), None)
            };

            let repo = create_repo(
                &db,
                source_owner.id,
                "held",
                None,
                false,
                &repo_root,
                org_id,
            )
            .await
            .expect("create repository");
            let seeded = SeededStorage::seed(
                &repo_root,
                &blob_storage,
                &oci_storage,
                &source_namespace,
                "held",
            )
            .await;

            // Exactly what the deletions do first, and the only state a transfer
            // that resolved a moment earlier can still discover.
            if let Some(org_id) = org_id {
                assert!(rg_db::ops::org_ops::begin_org_retirement(&db, org_id, None)
                    .await
                    .expect("claim the organization"));
            } else {
                assert!(user_ops::begin_user_retirement(&db, source_owner.id)
                    .await
                    .expect("claim the account"));
            }

            let refused = transfer_repo(
                &db,
                repo.id,
                source_owner.id,
                &source_namespace,
                "held",
                &destination.username,
                &repo_root,
                &blob_storage,
                &oci_storage,
                &crate::audit::AuditEvent::of_a_test(),
            )
            .await
            .expect_err("a transfer out of a retiring namespace must be refused");
            assert!(
                format!("{refused:#}").contains("being deleted"),
                "the refusal does not say the source is going away \
                 (source_is_an_organization = {source_is_an_organization}): {refused:#}"
            );

            seeded
                .assert_all_present(&blob_storage, "the refused transfer")
                .await;
            // Refused *before* the first move, not compensated after it. The
            // storage assertions above hold either way — a rollback puts
            // everything back — so what separates the two is whether the
            // destination namespace was ever touched at all: the first thing
            // `move_repository_storage_and_commit` does is create this directory,
            // and nothing removes it again.
            assert!(
                !repo_root.join(&destination.username).exists(),
                "the transfer started moving storage into a namespace it should have refused up \
                 front (source_is_an_organization = {source_is_an_organization})"
            );
            assert!(
                !repo_root
                    .join(format!("{}/held.git", destination.username))
                    .exists(),
                "the refused transfer left Git under the destination"
            );
            let row = repo_ops::find_by_id(&db, repo.id)
                .await
                .expect("read the repository row")
                .expect("the refused transfer destroyed the repository row");
            assert_eq!(
                (row.owner_id, row.org_id),
                (source_owner.id, org_id),
                "the refused transfer rewrote the owner of a repository in a retiring namespace"
            );
            // And no lease was left behind to block the deletion that refused it.
            assert!(
                repo_ops::transfer_lease_in_flight(
                    &db,
                    repo.id,
                    Utc::now() - repo_ops::TRANSFER_LEASE_STALE_AFTER
                )
                .await
                .expect("read the transfer lease")
                .is_none(),
                "a refused transfer left its lease behind"
            );
        }
    }

    /// The interleaving neither door can produce: the claim lands *after* the
    /// lease was taken, on the transfer's own ownership statement. The lease has
    /// already turned the deleter away, so what is under test is the second line
    /// — the source admission inside `transfer_owner` — which must roll the
    /// ownership update back and let the service return all four storage domains
    /// to the source rather than commit a move whose bytes the source's deleter
    /// is entitled to collect.
    #[tokio::test]
    async fn a_transfer_whose_source_is_claimed_on_its_own_statement_moves_everything_back() {
        for source_is_an_organization in [false, true] {
            let db = setup_db().await;
            let source_owner = user_ops::create_user(
                &db,
                "racing-source-owner",
                "racing-source-owner@example.invalid",
                "unused",
                "Racing Source Owner",
            )
            .await
            .expect("create source owner");
            let destination = user_ops::create_user(
                &db,
                "racing-destination",
                "racing-destination@example.invalid",
                "unused",
                "Racing Destination",
            )
            .await
            .expect("create destination owner");
            let sandbox = tempfile::tempdir().expect("create repository root");
            let repo_root = sandbox.path().join("repos");
            let blob_storage = LocalBlobStorage::new(&repo_root);
            let oci_storage = oci_storage_for(&repo_root);

            let (source_namespace, org_id) = if source_is_an_organization {
                let org = crate::org::create_org(
                    &db,
                    crate::user::service::LdapDirectories {
                        encryption_key: "test-encryption-key",
                        transport_policy: &Default::default(),
                    },
                    "racing-source-org",
                    None,
                    None,
                    source_owner.id,
                    "public",
                )
                .await
                .expect("create source organization");
                (org.name.clone(), Some(org.id))
            } else {
                (source_owner.username.clone(), None)
            };

            let repo = create_repo(
                &db,
                source_owner.id,
                "contested",
                None,
                false,
                &repo_root,
                org_id,
            )
            .await
            .expect("create repository");
            let seeded = SeededStorage::seed(
                &repo_root,
                &blob_storage,
                &oci_storage,
                &source_namespace,
                "contested",
            )
            .await;

            // `NEW.updated_at` is copied rather than a literal written, so the
            // marker carries the same timestamp encoding sea-orm itself writes
            // and the row stays readable — the same reason the destination-side
            // test does it this way.
            let claim_statement = if let Some(org_id) = org_id {
                format!("UPDATE organizations SET deleted_at = NEW.updated_at WHERE id = {org_id}")
            } else {
                format!(
                    "UPDATE users SET deleted_at = NEW.updated_at WHERE id = {}",
                    source_owner.id
                )
            };
            db.execute_unprepared(&format!(
                "CREATE TRIGGER claim_source_on_transfer \
                 AFTER UPDATE OF owner_id ON repositories \
                 WHEN NEW.id = {} \
                 BEGIN {claim_statement}; END",
                repo.id
            ))
            .await
            .expect("install the source claim trigger");

            let error = transfer_repo(
                &db,
                repo.id,
                source_owner.id,
                &source_namespace,
                "contested",
                &destination.username,
                &repo_root,
                &blob_storage,
                &oci_storage,
                &crate::audit::AuditEvent::of_a_test(),
            )
            .await
            .expect_err("a transfer out of a namespace being deleted must not stand");
            assert!(
                format!("{error:#}").contains("being deleted"),
                "the refusal does not say the source is going away \
                 (source_is_an_organization = {source_is_an_organization}): {error:#}"
            );

            seeded
                .assert_all_present(
                    &blob_storage,
                    "the transfer refused on its own ownership statement",
                )
                .await;
            assert!(
                !repo_root
                    .join(format!("{}/contested.git", destination.username))
                    .exists(),
                "the refused transfer left Git under the destination \
                 (source_is_an_organization = {source_is_an_organization})"
            );
            let row = repo_ops::find_by_id(&db, repo.id)
                .await
                .expect("read the repository row")
                .expect("the refused transfer destroyed the repository row");
            assert_eq!(
                (row.owner_id, row.org_id),
                (source_owner.id, org_id),
                "the refused transfer committed a move out of a namespace being retired \
                 (source_is_an_organization = {source_is_an_organization})"
            );
            assert!(
                repo_ops::transfer_lease_in_flight(
                    &db,
                    repo.id,
                    Utc::now() - repo_ops::TRANSFER_LEASE_STALE_AFTER
                )
                .await
                .expect("read the transfer lease")
                .is_none(),
                "the refused transfer left its lease behind"
            );
        }
    }

    /// A crashed transfer must not make a namespace permanently undeletable.
    /// The lease is an obstruction only while its holder is plausibly alive.
    #[tokio::test]
    async fn a_stale_transfer_lease_stops_blocking_the_namespace_it_was_moving_out_of() {
        let db = setup_db().await;
        let source = user_ops::create_user(
            &db,
            "stale-lease-source",
            "stale-lease-source@example.invalid",
            "unused",
            "Stale Lease Source",
        )
        .await
        .expect("create source owner");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let oci_storage = oci_storage_for(&repo_root);

        let repo = create_repo(&db, source.id, "abandoned", None, false, &repo_root, None)
            .await
            .expect("create repository");
        let _token = hold_transfer_lease(&db, &repo, "stale-lease-source", "elsewhere").await;

        // Age the hold past the staleness horizon, which is the only thing that
        // distinguishes a dead holder from a slow one.
        use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
        rg_db::entities::repository_transfer_lease::Entity::update_many()
            .col_expr(
                rg_db::entities::repository_transfer_lease::Column::Since,
                sea_orm::sea_query::Expr::value(
                    Utc::now()
                        - repo_ops::TRANSFER_LEASE_STALE_AFTER
                        - chrono::Duration::minutes(1),
                ),
            )
            .filter(rg_db::entities::repository_transfer_lease::Column::RepoId.eq(repo.id))
            .exec(&db)
            .await
            .expect("age the transfer lease");

        crate::user::service::delete_user(
            &db,
            None,
            &repo_root,
            &crate::blob_storage::shared_for_a_test(&repo_root),
            &oci_storage,
            source.id,
            &crate::audit::AuditEvent::of_a_test(),
        )
        .await
        .expect("a stale transfer lease must not block the deletion for ever");
        assert!(
            user_ops::find_by_id(&db, source.id)
                .await
                .expect("read the account")
                .is_none(),
            "the account survived a deletion that reported success"
        );
    }

    /// card_0213f024e077: once the guarded ownership transaction commits, nothing
    /// may turn the transfer into an error: an error would promise the caller
    /// that the source repository was restored.
    ///
    /// A deletion of the destination that arrives before the transfer has
    /// answered finds the repository still locked by it. It is refused, takes
    /// nothing apart, and goes through once the transfer is over.
    #[tokio::test]
    async fn a_delete_after_transfer_commit_cannot_turn_the_transfer_into_a_failure() {
        let db = setup_db().await;
        let source = user_ops::create_user(
            &db,
            "committed-transfer-source",
            "committed-transfer-source@example.invalid",
            "unused",
            "Committed Transfer Source",
        )
        .await
        .expect("create source owner");
        let destination_owner = user_ops::create_user(
            &db,
            "committed-transfer-destination",
            "committed-transfer-destination@example.invalid",
            "unused",
            "Committed Transfer Destination",
        )
        .await
        .expect("create destination owner");
        let destination = crate::org::create_org(
            &db,
            crate::user::service::LdapDirectories {
                encryption_key: "test-encryption-key",
                transport_policy: &Default::default(),
            },
            "committed-transfer-org",
            None,
            None,
            destination_owner.id,
            "public",
        )
        .await
        .expect("create destination organization");
        rg_db::ops::org_ops::add_org_member(&db, destination.id, source.id, "admin")
            .await
            .expect("let the source owner bring a repository in");
        let sandbox = tempfile::tempdir().expect("create repository root");
        let repo_root = sandbox.path().join("repos");
        let repo = create_repo(&db, source.id, "committed", None, false, &repo_root, None)
            .await
            .expect("create source repository");
        let blob_storage = LocalBlobStorage::new(&repo_root);
        let oci_storage = oci_storage_for(&repo_root);

        let delete_db = db.clone();
        let delete_root = repo_root.clone();
        let destination_id = destination.id;
        let destination_owner_id = destination_owner.id;
        let moved = transfer_repo_with_after_commit(
            &db,
            repo.id,
            source.id,
            &source.username,
            &repo.name,
            &destination.name,
            &repo_root,
            &blob_storage,
            &oci_storage,
            &crate::audit::AuditEvent::of_a_test(),
            move || async move {
                let delete_storage = LocalBlobStorage::new(&delete_root);
                let refused = crate::org::delete_org(
                    &delete_db,
                    &delete_root,
                    &delete_storage,
                    &oci_storage_for(&delete_root),
                    destination_id,
                    crate::org::OrgDeleteActor::Owner(destination_owner_id),
                    &crate::audit::AuditEvent::of_a_test(),
                )
                .await
                .expect_err("the transfer still holds the repository");
                assert!(
                    operation_lock::is_busy(&refused) && refused.is::<crate::error::Conflict>(),
                    "the deletion was refused, but not as one to try again later: {refused:#}"
                );
            },
        )
        .await
        .expect("the committed transfer must remain a successful operation");

        let source_tree = repo_root.join("committed-transfer-source/committed.git");
        let destination_tree = repo_root.join("committed-transfer-org/committed.git");
        assert_eq!(moved.id, repo.id);
        assert_eq!(moved.org_id, Some(destination.id));
        assert!(
            rg_db::ops::org_ops::org_is_active(&db, destination.id)
                .await
                .expect("read the destination after its refused deletion"),
            "the refused deletion left the organization closed"
        );
        let live = repo_ops::find_by_id(&db, repo.id)
            .await
            .expect("read the repository after the refused deletion")
            .expect("the refused deletion retired the transferred row");
        assert_eq!(live.org_id, Some(destination.id));
        assert!(
            destination_tree.exists() && !source_tree.exists(),
            "the transferred Git tree is not where its row says"
        );

        crate::org::delete_org(
            &db,
            &repo_root,
            &blob_storage,
            &oci_storage,
            destination.id,
            crate::org::OrgDeleteActor::Owner(destination_owner.id),
            &crate::audit::AuditEvent::of_a_test(),
        )
        .await
        .expect("delete the destination once the transfer is over");
        assert!(
            repo_ops::find_by_id(&db, repo.id)
                .await
                .expect("read the repository after destination deletion")
                .is_none(),
            "the destination deletion did not retire the transferred row"
        );
        assert!(
            !source_tree.exists(),
            "a successful transfer was compensated back into its deleted source state"
        );
        assert!(
            !destination_tree.exists(),
            "the destination deletion left the transferred Git tree live"
        );
    }

    /// A failed rollback cannot replace the original storage/DB error, so its
    /// only durable evidence is the warning. It must contain both namespaces
    /// and state the consequence, otherwise an operator cannot repair it.
    #[tokio::test]
    async fn failed_blob_compensation_logs_the_object_and_consequence() {
        let sandbox = tempfile::tempdir().expect("create blob root");
        let storage = RestoreFailingStorage {
            inner: LocalBlobStorage::new(sandbox.path()),
        };
        let live = BlobKey::new("packages/owner/repo").unwrap();
        let staged = BlobKey::new("_deleted/repositories/42/delete-id/packages").unwrap();
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        restore_blob_prefixes(
            &storage,
            &[StagedBlobPrefix {
                live: live.clone(),
                staged: staged.clone(),
            }],
            42,
        )
        .await;

        let rendered = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert!(rendered.contains(staged.as_str()), "{rendered}");
        assert!(rendered.contains(live.as_str()), "{rendered}");
        assert!(
            rendered.contains("active repository can no longer reach these blobs"),
            "{rendered}"
        );
    }

    /// Post-commit cleanup cannot be rolled back, so its 5xx and warning are
    /// the only operator-facing evidence. Both the staged and formerly-live
    /// paths must be present in that evidence.
    #[test]
    fn failed_filesystem_retirement_names_staged_and_live_paths() {
        let sandbox = tempfile::tempdir().expect("create filesystem root");
        let blocker = sandbox.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").expect("create ENOTDIR blocker");
        let staged = blocker.join("7.deleted-id");
        let live = sandbox.path().join("_ci_cache/7");
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let error = retire_repository_filesystem_directories(
            vec![StagedRepositoryFilesystemDirectory {
                live: live.clone(),
                staged: staged.clone(),
                kind: "CI cache directory",
                hint: crate::platform::fs::CI_CACHE_DIR_HINT,
            }],
            7,
        )
        .expect_err("ENOTDIR must make post-commit cleanup fail closed");

        let rendered_error = format!("{error:#}");
        assert!(
            rendered_error.contains(&staged.display().to_string()),
            "{rendered_error}"
        );
        assert!(
            rendered_error.contains(&live.display().to_string()),
            "{rendered_error}"
        );
        let rendered_log = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert!(
            rendered_log.contains(&staged.display().to_string()),
            "{rendered_log}"
        );
        assert!(
            rendered_log.contains(&live.display().to_string()),
            "{rendered_log}"
        );
        assert!(
            rendered_log.contains("staged data remains and must be removed by hand"),
            "{rendered_log}"
        );
    }
}

#[cfg(test)]
mod perm_cache_tests {
    use super::*;

    // These exercise the pure cache logic against a private `PermCache`, so they
    // neither perturb nor are perturbed by the process-global cache the rest of
    // the suite shares (all of which compiles into one test binary). No cross-test
    // serialization is needed — each test owns its instance.

    /// Stand-in for two databases open in one process.
    const DB_A: rg_db::InstanceId = 1;
    const DB_B: rg_db::InstanceId = 2;

    #[test]
    fn delayed_allowances_never_repopulate_revoked_access() {
        let cache = PermCache::default();
        for write in [false, true] {
            // A successful lookup started before revocation, then finishes
            // after invalidation. The next request must perform its own read.
            cache.set(DB_A, 1, Some(2), write, true);
            assert_eq!(cache.check(DB_A, 1, Some(2), write), None);
            cache.invalidate_user(DB_A, 1, 2);
            cache.set(DB_A, 1, Some(2), write, true);
            assert_eq!(cache.check(DB_A, 1, Some(2), write), None);
            cache.set(DB_A, 1, Some(2), write, false);
            assert_eq!(cache.check(DB_A, 1, Some(2), write), Some(false));
            cache.set(DB_A, 1, Some(2), write, true);
            assert_eq!(cache.check(DB_A, 1, Some(2), write), None);
        }
    }

    #[test]
    fn a_cached_refusal_expires_without_becoming_a_grant() {
        let cache = PermCache::default();
        let expired = Instant::now() - PERM_CACHE_TTL - Duration::from_secs(1);
        cache.set_at(DB_A, 1, Some(2), false, false, expired);
        assert_eq!(cache.check(DB_A, 1, Some(2), false), None);
    }

    #[test]
    fn invalidate_user_drops_only_that_user_read_and_write() {
        let cache = PermCache::default();
        let (repo, user, other) = (910_001, 42, 43);
        cache.set(DB_A, repo, Some(user), false, false);
        cache.set(DB_A, repo, Some(user), true, false);
        cache.set(DB_A, repo, Some(other), false, false);

        cache.invalidate_user(DB_A, repo, user);

        assert_eq!(cache.check(DB_A, repo, Some(user), false), None);
        assert_eq!(cache.check(DB_A, repo, Some(user), true), None);
        // Other users on the same repo are untouched.
        assert_eq!(cache.check(DB_A, repo, Some(other), false), Some(false));
    }

    #[test]
    fn invalidate_repo_drops_all_entries_for_that_repo_only() {
        let cache = PermCache::default();
        let (repo, keep) = (910_002, 910_003);
        cache.set(DB_A, repo, None, false, false);
        cache.set(DB_A, repo, Some(7), true, false);
        cache.set(DB_A, keep, Some(7), true, false);

        cache.invalidate_repo(DB_A, repo);

        assert_eq!(cache.check(DB_A, repo, None, false), None);
        assert_eq!(cache.check(DB_A, repo, Some(7), true), None);
        assert_eq!(cache.check(DB_A, keep, Some(7), true), Some(false));
    }

    #[test]
    fn invalidate_all_clears_everything_of_that_database() {
        let cache = PermCache::default();
        cache.set(DB_A, 910_004, Some(1), false, false);
        cache.set(DB_A, 910_005, Some(2), true, false);
        cache.set(DB_B, 910_004, Some(1), false, false);

        cache.invalidate_all(DB_A);

        assert_eq!(cache.check(DB_A, 910_004, Some(1), false), None);
        assert_eq!(cache.check(DB_A, 910_005, Some(2), true), None);
        // Another database's entries are not this database's business.
        assert_eq!(cache.check(DB_B, 910_004, Some(1), false), Some(false));
    }

    /// A miss used to sweep the whole map on every `set`, so k misses inside
    /// one TTL cost O(k²) under the exclusive lock. The sweep now runs at most
    /// once per TTL: an expired entry survives a `set` made soon after the last
    /// sweep, and is gone after the first `set` a TTL later.
    #[test]
    fn expired_entries_are_swept_at_most_once_per_ttl() {
        let cache = PermCache::default();
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let repos = |cache: &PermCache| {
            let mut repos: Vec<i64> = cache
                .entries
                .read()
                .unwrap()
                .map
                .keys()
                .map(|(_, repo, _, _)| *repo)
                .collect();
            repos.sort_unstable();
            repos
        };
        let ttl = PERM_CACHE_TTL.as_secs();

        // The first set sweeps (nothing to sweep yet) and anchors the throttle.
        cache.set_at(DB_A, 1, Some(1), false, false, at(0));
        cache.set_at(DB_A, 2, Some(1), false, false, at(ttl - 1));
        // A TTL after the first sweep: due, so entry 1 (now expired) goes.
        cache.set_at(DB_A, 3, Some(1), false, false, at(ttl));
        assert_eq!(repos(&cache), vec![2, 3]);

        // Entry 2 has expired by now, but the last sweep was less than a TTL
        // ago: this set must not pay for another walk over the map.
        cache.set_at(DB_A, 4, Some(1), false, false, at(2 * ttl - 1));
        assert_eq!(
            repos(&cache),
            vec![2, 3, 4],
            "a set inside the throttle window must not sweep"
        );

        // A TTL after the previous sweep, the next set sweeps again.
        cache.set_at(DB_A, 5, Some(1), false, false, at(2 * ttl));
        assert_eq!(repos(&cache), vec![4, 5]);
    }

    /// The bug the instance component of the key exists to prevent: two
    /// databases whose row ids collide (which is every pair of them, since ids
    /// restart at 1) must not answer each other's questions.
    #[test]
    fn identical_ids_in_two_databases_are_separate_decisions() {
        let cache = PermCache::default();
        let (repo, actor) = (1, Some(2));

        // Same identifiers in independent databases must keep independent refusals.
        cache.set(DB_A, repo, actor, false, false);
        cache.set(DB_B, repo, actor, false, false);

        assert_eq!(cache.check(DB_A, repo, actor, false), Some(false));
        assert_eq!(cache.check(DB_B, repo, actor, false), Some(false));

        // Nor may invalidating one reach into the other.
        cache.invalidate_user(DB_A, repo, 2);
        assert_eq!(cache.check(DB_A, repo, actor, false), None);
        assert_eq!(cache.check(DB_B, repo, actor, false), Some(false));
    }
}

/// DB-backed coverage of the access-control matrix: owner / anonymous /
/// collaborator (read·write·admin) / org role / write-team / admin-team, plus
/// the permission-cache invalidation contract (a revoked grant must actually
/// disappear without an invalidation or TTL delay).
#[cfg(test)]
mod permission_matrix_tests {
    use super::*;
    use rg_db::entities::{repo_collaborator, repository};
    use rg_db::ops::{org_ops, repo_collaborator_ops};
    use sea_orm::{ConnectOptions, Database};

    // Each test opens its own in-memory database and every one of them reuses
    // the same small autoincrement ids (repo 1, user 1, …). What keeps these
    // tests out of each other's way is the instance component of the cache key:
    // a decision cached for one database is unreachable from another, so the
    // tests need neither a shared lock nor a cache flush on entry.

    async fn setup_db() -> DatabaseConnection {
        let mut opt = ConnectOptions::new("sqlite::memory:");
        opt.max_connections(1);
        let db = Database::connect(opt).await.expect("connect in-memory db");
        rg_db::run_migrations(&db).await.expect("run migrations");
        db
    }

    async fn mk_user(db: &DatabaseConnection) -> i64 {
        let tag = uuid::Uuid::new_v4().simple().to_string();
        user_ops::create_user(
            db,
            &format!("u_{tag}"),
            &format!("{tag}@example.test"),
            "",
            "",
        )
        .await
        .expect("create user")
        .id
    }

    async fn mk_repo(
        db: &DatabaseConnection,
        owner_id: i64,
        org_id: Option<i64>,
        is_private: bool,
    ) -> repository::Model {
        let now = Utc::now();
        let tag = uuid::Uuid::new_v4().simple().to_string();
        repo_ops::create(
            db,
            RepoActiveModel {
                owner_id: Set(owner_id),
                name: Set(format!("r_{tag}")),
                description: Set(None),
                is_private: Set(is_private),
                default_branch: Set("main".to_string()),
                org_id: Set(org_id),
                stars_count: Set(0),
                forks_count: Set(0),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            },
        )
        .await
        .expect("create repo")
    }

    async fn add_collab(db: &DatabaseConnection, repo_id: i64, user_id: i64, permission: &str) {
        repo_collaborator_ops::create(
            db,
            repo_collaborator::ActiveModel {
                id: sea_orm::NotSet,
                repo_id: Set(repo_id),
                user_id: Set(user_id),
                permission: Set(permission.to_string()),
                created_at: Set(Utc::now()),
            },
        )
        .await
        .expect("add collaborator");
    }

    #[tokio::test]
    async fn owner_has_full_access_others_denied_on_private() {
        let db = setup_db().await;
        let owner = mk_user(&db).await;
        let repo = mk_repo(&db, owner, None, true).await;

        // Owner: read + write + admin.
        assert!(can_read_repo(&db, &repo, Some(owner)).await.unwrap());
        assert!(can_write_repo(&db, &repo, Some(owner)).await.unwrap());
        assert!(can_admin_repo(&db, &repo, Some(owner)).await.unwrap());

        // Anonymous: nothing on a private repo.
        assert!(!can_read_repo(&db, &repo, None).await.unwrap());
        assert!(!can_write_repo(&db, &repo, None).await.unwrap());
        assert!(!can_admin_repo(&db, &repo, None).await.unwrap());

        // Unrelated authenticated user: nothing.
        let stranger = mk_user(&db).await;
        assert!(!can_read_repo(&db, &repo, Some(stranger)).await.unwrap());
        assert!(!can_write_repo(&db, &repo, Some(stranger)).await.unwrap());
        assert!(!can_admin_repo(&db, &repo, Some(stranger)).await.unwrap());
    }

    #[tokio::test]
    async fn public_repo_is_world_readable_but_write_stays_restricted() {
        let db = setup_db().await;
        let owner = mk_user(&db).await;
        let stranger = mk_user(&db).await;
        let repo = mk_repo(&db, owner, None, false).await; // public

        // Readable by anyone, including anonymous.
        assert!(can_read_repo(&db, &repo, None).await.unwrap());
        assert!(can_read_repo(&db, &repo, Some(stranger)).await.unwrap());

        // The public flag never grants write/admin.
        assert!(!can_write_repo(&db, &repo, Some(stranger)).await.unwrap());
        assert!(!can_admin_repo(&db, &repo, Some(stranger)).await.unwrap());
        assert!(can_write_repo(&db, &repo, Some(owner)).await.unwrap());
    }

    #[tokio::test]
    async fn collaborator_levels_grant_expected_access() {
        let db = setup_db().await;
        let owner = mk_user(&db).await;
        let repo = mk_repo(&db, owner, None, true).await;

        // read → read only.
        let reader = mk_user(&db).await;
        add_collab(&db, repo.id, reader, "read").await;
        assert!(can_read_repo(&db, &repo, Some(reader)).await.unwrap());
        assert!(!can_write_repo(&db, &repo, Some(reader)).await.unwrap());
        assert!(!can_admin_repo(&db, &repo, Some(reader)).await.unwrap());

        // write → read + write, not admin.
        let writer = mk_user(&db).await;
        add_collab(&db, repo.id, writer, "write").await;
        assert!(can_read_repo(&db, &repo, Some(writer)).await.unwrap());
        assert!(can_write_repo(&db, &repo, Some(writer)).await.unwrap());
        assert!(!can_admin_repo(&db, &repo, Some(writer)).await.unwrap());

        // admin → read + write + admin.
        let admin = mk_user(&db).await;
        add_collab(&db, repo.id, admin, "admin").await;
        assert!(can_read_repo(&db, &repo, Some(admin)).await.unwrap());
        assert!(can_write_repo(&db, &repo, Some(admin)).await.unwrap());
        assert!(can_admin_repo(&db, &repo, Some(admin)).await.unwrap());
    }

    /// Security audit PR #11: on an organization repository `owner_id` is not
    /// a grant. The creator — whom the column names — loses every level once
    /// their membership row is gone, the `owner` role is what owns the
    /// repository, and the `admin` role administers without owning. A
    /// personal repository keeps the column's meaning.
    #[tokio::test]
    async fn org_repo_rights_come_from_membership_roles_not_owner_id() {
        use sea_orm::{ColumnTrait as _, EntityTrait as _, QueryFilter as _};

        let db = setup_db().await;
        let creator = mk_user(&db).await;
        let org_name = format!("org_{}", uuid::Uuid::new_v4().simple());
        let org = org_ops::create_org(&db, &org_name, None, None, creator, "private")
            .await
            .unwrap();
        // `owner_id = creator`, as `resolve_owner` stores it.
        let repo = mk_repo(&db, creator, Some(org.id), true).await;
        let other_owner = mk_user(&db).await;
        org_ops::add_org_member(&db, org.id, other_owner, "owner")
            .await
            .unwrap();
        let org_admin = mk_user(&db).await;
        org_ops::add_org_member(&db, org.id, org_admin, "admin")
            .await
            .unwrap();

        assert!(can_own_repo(&db, &repo, Some(creator)).await.unwrap());
        assert!(can_own_repo(&db, &repo, Some(other_owner)).await.unwrap());
        assert!(!can_own_repo(&db, &repo, Some(org_admin)).await.unwrap());
        assert!(can_admin_repo(&db, &repo, Some(org_admin)).await.unwrap());
        assert!(!can_own_repo(&db, &repo, None).await.unwrap());

        rg_db::entities::organization_member::Entity::delete_many()
            .filter(rg_db::entities::organization_member::Column::OrgId.eq(org.id))
            .filter(rg_db::entities::organization_member::Column::UserId.eq(creator))
            .exec(&db)
            .await
            .unwrap();
        invalidate_perm_cache_all(&db);
        assert_eq!(repo.owner_id, creator, "the column still names the creator");
        assert!(!can_read_repo(&db, &repo, Some(creator)).await.unwrap());
        assert!(!can_write_repo(&db, &repo, Some(creator)).await.unwrap());
        assert!(!can_admin_repo(&db, &repo, Some(creator)).await.unwrap());
        assert!(!can_own_repo(&db, &repo, Some(creator)).await.unwrap());
        assert!(
            readers_among(&db, &repo, &[creator, other_owner])
                .await
                .unwrap()
                .into_iter()
                .eq([other_owner]),
            "a fan-out must not count the column as a reader"
        );

        let personal = mk_repo(&db, creator, None, true).await;
        assert!(can_own_repo(&db, &personal, Some(creator)).await.unwrap());
        assert!(can_read_repo(&db, &personal, Some(creator)).await.unwrap());
        assert!(!can_own_repo(&db, &personal, Some(other_owner))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn org_roles_and_team_permissions_control_access() {
        let db = setup_db().await;

        let org_owner = mk_user(&db).await;
        let org_name = format!("org_{}", uuid::Uuid::new_v4().simple());
        let org = org_ops::create_org(&db, &org_name, None, None, org_owner, "private")
            .await
            .unwrap();
        // Repo owned by the org (owner_id is the org owner, org_id set).
        let repo = mk_repo(&db, org_owner, Some(org.id), true).await;

        // Plain org member: read yes, write/admin no.
        let member = mk_user(&db).await;
        org_ops::add_org_member(&db, org.id, member, "member")
            .await
            .unwrap();
        assert!(can_read_repo(&db, &repo, Some(member)).await.unwrap());
        assert!(!can_write_repo(&db, &repo, Some(member)).await.unwrap());
        assert!(!can_admin_repo(&db, &repo, Some(member)).await.unwrap());

        // Org "admin" role: write + admin.
        let org_admin = mk_user(&db).await;
        org_ops::add_org_member(&db, org.id, org_admin, "admin")
            .await
            .unwrap();
        assert!(can_read_repo(&db, &repo, Some(org_admin)).await.unwrap());
        assert!(can_write_repo(&db, &repo, Some(org_admin)).await.unwrap());
        assert!(can_admin_repo(&db, &repo, Some(org_admin)).await.unwrap());

        // Member of a write-permission team: write yes, admin no.
        let team_writer = mk_user(&db).await;
        org_ops::add_org_member(&db, org.id, team_writer, "member")
            .await
            .unwrap();
        let write_team = org_ops::create_team(&db, org.id, "writers", None, "write")
            .await
            .unwrap();
        org_ops::add_team_member(&db, write_team.id, team_writer, "member", None)
            .await
            .unwrap();
        assert!(can_write_repo(&db, &repo, Some(team_writer)).await.unwrap());
        assert!(!can_admin_repo(&db, &repo, Some(team_writer)).await.unwrap());

        // Member of an admin-permission team: admin (and therefore write) yes.
        let team_admin = mk_user(&db).await;
        org_ops::add_org_member(&db, org.id, team_admin, "member")
            .await
            .unwrap();
        let admin_team = org_ops::create_team(&db, org.id, "admins", None, "admin")
            .await
            .unwrap();
        org_ops::add_team_member(&db, admin_team.id, team_admin, "member", None)
            .await
            .unwrap();
        assert!(can_admin_repo(&db, &repo, Some(team_admin)).await.unwrap());
        assert!(can_write_repo(&db, &repo, Some(team_admin)).await.unwrap());
    }

    /// `readers_among` restates `can_read_repo`'s rules for a page of people at
    /// once (the watch fan-out). The two must not drift: for every kind of
    /// account the single check tells apart, on a private personal repository,
    /// a private organisation repository and a public one, the batch answers
    /// exactly what the single check answers.
    #[tokio::test]
    async fn readers_among_agrees_with_can_read_repo() {
        let db = setup_db().await;
        let owner = mk_user(&db).await;
        let org_owner = mk_user(&db).await;
        let org_name = format!("org_{}", uuid::Uuid::new_v4().simple());
        let org = org_ops::create_org(&db, &org_name, None, None, org_owner, "private")
            .await
            .unwrap();

        let collaborator = mk_user(&db).await;
        let org_member = mk_user(&db).await;
        org_ops::add_org_member(&db, org.id, org_member, "member")
            .await
            .unwrap();
        let org_admin = mk_user(&db).await;
        org_ops::add_org_member(&db, org.id, org_admin, "admin")
            .await
            .unwrap();
        let stranger = mk_user(&db).await;
        let gone = i64::MAX;

        let personal = mk_repo(&db, owner, None, true).await;
        let org_repo = mk_repo(&db, org_owner, Some(org.id), true).await;
        let public = mk_repo(&db, owner, None, false).await;
        for repo in [&personal, &org_repo] {
            add_collab(&db, repo.id, collaborator, "read").await;
        }

        let everyone = [
            owner,
            org_owner,
            collaborator,
            org_member,
            org_admin,
            stranger,
            gone,
        ];
        for repo in [&personal, &org_repo, &public] {
            let batch = readers_among(&db, repo, &everyone).await.unwrap();
            for user in everyone {
                assert_eq!(
                    batch.contains(&user),
                    can_read_repo(&db, repo, Some(user)).await.unwrap(),
                    "readers_among and can_read_repo disagree about user {user} on repo {} \
                     (private: {}, org: {:?})",
                    repo.id,
                    repo.is_private,
                    repo.org_id
                );
            }
        }
        // The matrix is not vacuous: each repository admits someone and, when
        // private, refuses someone.
        let personal_readers = readers_among(&db, &personal, &everyone).await.unwrap();
        assert!(personal_readers.contains(&collaborator) && !personal_readers.contains(&stranger));
        let org_readers = readers_among(&db, &org_repo, &everyone).await.unwrap();
        assert!(org_readers.contains(&org_member) && !org_readers.contains(&owner));
    }

    /// `held_without_a_grant` restates what the three single checks decide, less
    /// the collaborator row. For everybody without such a row, on a private
    /// repository, the two have to say the same; a row changes nothing in it.
    #[tokio::test]
    async fn what_is_held_without_a_grant_agrees_with_the_single_checks() {
        let db = setup_db().await;
        let owner = mk_user(&db).await;
        let org_owner = mk_user(&db).await;
        let org_name = format!("org_{}", uuid::Uuid::new_v4().simple());
        let org = org_ops::create_org(&db, &org_name, None, None, org_owner, "private")
            .await
            .unwrap();
        let mut everyone = vec![owner, org_owner, mk_user(&db).await];
        for (role, team) in [
            ("member", None),
            ("admin", None),
            ("member", Some("read")),
            ("member", Some("write")),
            ("member", Some("admin")),
        ] {
            let user = mk_user(&db).await;
            org_ops::add_org_member(&db, org.id, user, role)
                .await
                .unwrap();
            if let Some(permission) = team {
                let team = org_ops::create_team(&db, org.id, permission, None, permission)
                    .await
                    .unwrap();
                org_ops::add_team_member(&db, team.id, user, "member", None)
                    .await
                    .unwrap();
            }
            everyone.push(user);
        }

        let personal = mk_repo(&db, owner, None, true).await;
        let org_repo = mk_repo(&db, org_owner, Some(org.id), true).await;
        let mut seen = std::collections::BTreeSet::new();
        for repo in [&personal, &org_repo] {
            for user in &everyone {
                let held = held_without_a_grant(&db, repo, *user).await.unwrap();
                let checked = if can_admin_repo(&db, repo, Some(*user)).await.unwrap() {
                    Some("admin")
                } else if can_write_repo(&db, repo, Some(*user)).await.unwrap() {
                    Some("write")
                } else if can_read_repo(&db, repo, Some(*user)).await.unwrap() {
                    Some("read")
                } else {
                    None
                };
                assert_eq!(held, checked, "user {user} on repo {}", repo.id);
                seen.insert(held);
            }
        }
        assert_eq!(seen.len(), 4, "not every answer was met: {seen:?}");

        let guest = everyone[2];
        add_collab(&db, org_repo.id, guest, "admin").await;
        assert_eq!(
            held_without_a_grant(&db, &org_repo, guest).await.unwrap(),
            None,
            "the grant itself was counted"
        );
    }

    /// Revocation must be effective even when no cache invalidation ran.
    #[tokio::test]
    async fn revoked_collaborator_access_does_not_need_invalidation() {
        let db = setup_db().await;
        let owner = mk_user(&db).await;
        let repo = mk_repo(&db, owner, None, true).await;
        let collab = mk_user(&db).await;
        add_collab(&db, repo.id, collab, "write").await;

        // Exercise both paths before revocation; neither may preserve the grant.
        assert!(can_read_repo(&db, &repo, Some(collab)).await.unwrap());
        assert!(can_write_repo(&db, &repo, Some(collab)).await.unwrap());

        // Revoke in the DB without invalidating the checking pool.
        assert!(
            repo_collaborator_ops::delete_by_repo_and_user(&db, None, repo.id, collab)
                .await
                .unwrap(),
            "the revocation matched no row, so the rest of the test proves nothing"
        );
        assert!(
            !can_read_repo(&db, &repo, Some(collab)).await.unwrap(),
            "a revoked read grant survived without invalidation"
        );
        assert!(
            !can_write_repo(&db, &repo, Some(collab)).await.unwrap(),
            "a revoked write grant survived without invalidation"
        );

        // Invalidation cannot change a revoked grant back into an allowance.
        invalidate_perm_cache_user(&db, repo.id, collab);
        assert!(!can_read_repo(&db, &repo, Some(collab)).await.unwrap());
        assert!(!can_write_repo(&db, &repo, Some(collab)).await.unwrap());
    }

    #[tokio::test]
    async fn revocation_through_another_pool_needs_no_shared_invalidation() {
        let directory = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("permissions.db").display()
        );
        let mut options = ConnectOptions::new(&url);
        options.max_connections(1);
        let read = Database::connect(options).await.unwrap();
        rg_db::run_migrations(&read).await.unwrap();
        let write = rg_db::open_write_pool(&url, 5, 30, &read).await.unwrap();
        assert_ne!(rg_db::instance_id(&read), rg_db::instance_id(&write));
        let owner = mk_user(&read).await;
        let repo = mk_repo(&read, owner, None, true).await;
        for invalidate_writer in [false, true] {
            let collaborator = mk_user(&read).await;
            add_collab(&read, repo.id, collaborator, "write").await;
            assert!(can_read_repo(&read, &repo, Some(collaborator))
                .await
                .unwrap());
            assert!(can_write_repo(&read, &repo, Some(collaborator))
                .await
                .unwrap());
            assert!(repo_collaborator_ops::delete_by_repo_and_user(
                &write,
                None,
                repo.id,
                collaborator
            )
            .await
            .unwrap());
            if invalidate_writer {
                invalidate_perm_cache_user(&write, repo.id, collaborator);
            }
            assert!(!can_read_repo(&read, &repo, Some(collaborator))
                .await
                .unwrap());
            assert!(!can_write_repo(&read, &repo, Some(collaborator))
                .await
                .unwrap());

            // The remaining cache holds refusals. A grant from another pool
            // may wait for the bounded TTL or an invalidation of this pool.
            add_collab(&write, repo.id, collaborator, "write").await;
            assert!(!can_read_repo(&read, &repo, Some(collaborator))
                .await
                .unwrap());
            assert!(!can_write_repo(&read, &repo, Some(collaborator))
                .await
                .unwrap());
            invalidate_perm_cache_user(&read, repo.id, collaborator);
            assert!(can_read_repo(&read, &repo, Some(collaborator))
                .await
                .unwrap());
            assert!(can_write_repo(&read, &repo, Some(collaborator))
                .await
                .unwrap());
        }

        let org = org_ops::create_org(&read, "two-pool-org", None, None, owner, "private")
            .await
            .unwrap();
        let org_repo = mk_repo(&read, owner, Some(org.id), true).await;
        let member = mk_user(&read).await;
        org_ops::add_org_member(&read, org.id, member, "member")
            .await
            .unwrap();
        let team = org_ops::create_team(&read, org.id, "writers", None, "write")
            .await
            .unwrap();
        org_ops::add_team_member(&read, team.id, member, "member", None)
            .await
            .unwrap();
        assert!(can_read_repo(&read, &org_repo, Some(member)).await.unwrap());
        assert!(can_write_repo(&read, &org_repo, Some(member))
            .await
            .unwrap());
        org_ops::remove_org_member(&write, org.id, member, member)
            .await
            .unwrap();
        invalidate_perm_cache_all(&write);
        assert!(!can_read_repo(&read, &org_repo, Some(member)).await.unwrap());
        assert!(!can_write_repo(&read, &org_repo, Some(member))
            .await
            .unwrap());
    }

    /// Two databases in one process, with colliding row ids and opposite correct
    /// answers for the very same `(repo_id, actor_id, read)` question — the
    /// shape that made the private-repo integration tests answer each other's
    /// question and fail in both directions.
    ///
    /// The ids are asserted to collide rather than assumed to: a fresh database
    /// hands out `repo 1` and `user 2` to both sides, and if that ever stopped
    /// being true this test would quietly stop testing anything.
    #[tokio::test]
    async fn a_decision_cached_for_one_database_does_not_answer_for_another() {
        // Database A: an outsider must NOT read the private repo.
        let db_a = setup_db().await;
        let owner_a = mk_user(&db_a).await;
        let repo_a = mk_repo(&db_a, owner_a, None, true).await;
        let outsider = mk_user(&db_a).await;

        // Database B: the same ids, but here the actor is a collaborator and
        // must read it.
        let db_b = setup_db().await;
        let owner_b = mk_user(&db_b).await;
        let repo_b = mk_repo(&db_b, owner_b, None, true).await;
        let collab = mk_user(&db_b).await;
        add_collab(&db_b, repo_b.id, collab, "read").await;

        assert_eq!(
            (repo_a.id, outsider),
            (repo_b.id, collab),
            "the two databases must hand out colliding ids for this to test anything"
        );

        // Poison first, in the order that used to break: the negative decision
        // is cached, then the other database asks the same key.
        assert!(!can_read_repo(&db_a, &repo_a, Some(outsider)).await.unwrap());
        assert!(
            can_read_repo(&db_b, &repo_b, Some(collab)).await.unwrap(),
            "database B's collaborator was answered with database A's refusal"
        );

        // A successful check in B must not change A either.
        assert!(
            !can_read_repo(&db_a, &repo_a, Some(outsider)).await.unwrap(),
            "database A's outsider was let in by database B's grant"
        );
    }
}
