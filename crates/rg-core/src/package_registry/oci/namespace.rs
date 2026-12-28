//! One storage namespace per OCI repository: the spelling its row carries.
//!
//! A registry path names a repository by `owner/repo`, and the database decides
//! which spellings reach it. On SQLite and PostgreSQL that is the exact name;
//! on MySQL's default collation `alice/myrepo` finds `Alice/MyRepo` — and
//! `docker` only ever sends lowercase. Storage keys used to be built from the
//! request's spelling, so one repository could hold its layers and manifests
//! under several prefixes, while deletion and transfer walk only the row's: the
//! other copies outlived the repository, and a pull under the row's spelling
//! answered `404` for layers that were present (card_7e82c1b1f642).
//!
//! Keys are now built from the row ([`crate::repo::service::find_repo_and_namespace_by_owner_name`]).
//! [`fold_variant_namespaces`] moves what was written before that, at startup,
//! and rewrites the blob rows to the keys their bytes now live under. Reads
//! still fall back to the key a row recorded (`*_or_recorded` on
//! [`super::storage::OciStorage`]), so an object a failed fold left behind is
//! not lost to a pull.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Context as _;
use sea_orm::DatabaseConnection;

use super::storage::OciStorage;
use crate::blob_storage::BlobKey;
use crate::operation_lock::{self, Subject};
use rg_db::entities::repository::Entity as Repository;

/// What one [`fold_variant_namespaces`] pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FoldReport {
    /// Variant prefixes folded into their repository's own.
    pub namespaces: usize,
    /// Objects moved between prefixes.
    pub objects: usize,
    /// Blob rows pointed at their new key.
    pub rows: usize,
    /// Repositories or prefixes left as they were because a step failed; they
    /// are retried on the next start, and reads keep using the recorded key.
    pub failed: usize,
}

/// The namespace prefix of a stored OCI key — its first three segments, as
/// the key spells them (`oci/<owner>/<repo>`, percent-encoded).
fn key_prefix(storage_path: &str) -> Option<&str> {
    let mut boundaries = storage_path.match_indices('/').map(|(index, _)| index);
    let (_, _, end) = (boundaries.next()?, boundaries.next()?, boundaries.next()?);
    let prefix = &storage_path[..end];
    prefix.starts_with("oci/").then_some(prefix)
}

/// Where a repository's images belong, and the blob rows that say otherwise.
struct Registry {
    repository: rg_db::entities::repository::Model,
    owner: String,
    canonical: BlobKey,
    misplaced: Vec<rg_db::entities::oci_blob::Model>,
}

impl Registry {
    /// Nothing for a repository that is gone: its storage is the deletion's to
    /// retire.
    async fn read(
        db: &DatabaseConnection,
        oci_repo: &rg_db::entities::oci_repository::Model,
    ) -> anyhow::Result<Option<Self>> {
        let Some(repository) = rg_db::ops::repo_ops::find_by_id(db, oci_repo.repo_id).await? else {
            return Ok(None);
        };
        let owner = crate::repo::service::repository_namespace_name(
            db,
            repository.owner_id,
            repository.org_id,
        )
        .await?;
        let canonical = OciStorage::repository_prefix(&owner, &repository.name)?;
        // Compared byte for byte, here and not in SQL: a `LIKE` on the very
        // collation that caused this would call the variant the same prefix.
        let misplaced = rg_db::ops::oci_ops::list_blobs(db, oci_repo.id)
            .await?
            .into_iter()
            .filter(|blob| {
                key_prefix(&blob.storage_path).is_some_and(|prefix| prefix != canonical.as_str())
            })
            .collect();
        Ok(Some(Self {
            repository,
            owner,
            canonical,
            misplaced,
        }))
    }

    /// Whether `prefix` is this repository's own name in another case, and what
    /// is stored there therefore its own.
    ///
    /// Every other prefix can only be an address the repository moved away from,
    /// which took the bytes along, and somebody else may live there by now (F66).
    /// The names this one is known by are another matter: nobody can take them
    /// while its rows hold the folded names. A pair that differs only in case and
    /// predates that rule is told apart by looking.
    async fn is_own_spelling(&self, db: &DatabaseConnection, prefix: &str) -> anyhow::Result<bool> {
        let decoded: Vec<String> = prefix
            .split('/')
            .skip(1)
            .filter_map(|segment| Some(urlencoding::decode(segment).ok()?.into_owned()))
            .collect();
        let [owner, name] = decoded.as_slice() else {
            return Ok(false);
        };
        let Self { repository, .. } = self;
        let same = |left: &str, right: &str| left.to_lowercase() == right.to_lowercase();
        if !same(owner, &self.owner) || !same(name, &repository.name) {
            return Ok(false);
        }
        if *owner != self.owner {
            let holder = match repository.org_id {
                Some(id) => ("org".to_string(), id),
                None => ("user".to_string(), repository.owner_id),
            };
            let holds_the_name =
                rg_db::ops::owner_name_ops::find_holder_in_any_case(db, &self.owner).await?
                    == Some(holder);
            if !holds_the_name || is_an_owner(db, owner).await? {
                return Ok(false);
            }
        }
        if *name != repository.name {
            let holder = rg_db::ops::repo_ops::find_in_namespace_by_name_key(
                db,
                repository.owner_id,
                repository.org_id,
                &repository.name,
            )
            .await?;
            let twin = crate::repo::service::find_repo_by_owner_name(db, &self.owner, name).await?;
            if holder.is_none_or(|holder| holder.id != repository.id)
                || twin.is_some_and(|twin| twin.id != repository.id)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Whether an account or organization is called exactly `name`.
async fn is_an_owner(db: &DatabaseConnection, name: &str) -> anyhow::Result<bool> {
    let user = rg_db::ops::user_ops::find_by_username(db, name).await?;
    let org = rg_db::ops::org_ops::get_org_by_name(db, name).await?;
    Ok(user.is_some_and(|user| user.username == name) || org.is_some_and(|org| org.name == name))
}

/// Move every OCI object stored under a spelling of its repository's
/// namespace other than the row's own, and point the blob rows at where their
/// bytes went. Run at startup, before the registry serves a request.
///
/// Another server may be renaming a repository meanwhile, so nothing is changed
/// on the strength of what was read without the repository's
/// [`operation_lock`]: that only finds the repositories worth taking it for.
///
/// Never fails the start: a repository it cannot settle is logged and counted,
/// and everything about it stays readable through the recorded key.
pub async fn fold_variant_namespaces(
    db: &DatabaseConnection,
    storage: &OciStorage,
    repo_root: &Path,
) -> FoldReport {
    let mut report = FoldReport::default();
    let repositories = match rg_db::ops::oci_ops::list_repositories(db, None).await {
        Ok(repositories) => repositories,
        Err(error) => {
            tracing::warn!(error = %error, "could not list OCI repositories to settle their storage namespaces");
            report.failed += 1;
            return report;
        }
    };

    for oci_repo in repositories {
        let folded = async {
            match Registry::read(db, &oci_repo).await? {
                Some(registry) if !registry.misplaced.is_empty() => {}
                _ => return anyhow::Ok(()),
            }
            let subject = Subject::Repository(oci_repo.repo_id);
            let lock = operation_lock::attempt(repo_root, subject)
                .await?
                .context("another server is moving or deleting the repository")?;
            lock.scope(async {
                // The process that held the lock before may have died with the
                // commit of a rename under way: wait for the address it leaves.
                rg_db::read_decided::<Repository>(db, oci_repo.repo_id).await?;
                match Registry::read(db, &oci_repo).await? {
                    Some(registry) => fold_registry(db, storage, &registry, &mut report).await,
                    None => anyhow::Ok(()),
                }
            })
            .await
        }
        .await;
        if let Err(error) = folded {
            tracing::warn!(
                repo_id = oci_repo.repo_id,
                error = %format!("{error:#}"),
                "could not settle the storage namespace of an OCI repository; the next start tries \
                 again, and its blobs stay readable under the keys their rows recorded"
            );
            report.failed += 1;
        }
    }
    report
}

/// Bring the misplaced blobs of one repository home. The caller holds its lock
/// and has read `registry` under it.
async fn fold_registry(
    db: &DatabaseConnection,
    storage: &OciStorage,
    registry: &Registry,
    report: &mut FoldReport,
) -> anyhow::Result<()> {
    let Registry {
        repository,
        owner,
        canonical,
        misplaced,
    } = registry;
    let variants: BTreeSet<&str> = misplaced
        .iter()
        .filter_map(|blob| key_prefix(&blob.storage_path))
        .collect();

    for variant in variants {
        // One that is no key, such as `oci/alice/.github`, holds nothing.
        if let Ok(source) = BlobKey::new(variant) {
            if registry.is_own_spelling(db, variant).await? {
                report.objects += storage
                    .merge_namespace(&source, owner, &repository.name)
                    .await
                    .with_context(|| format!("failed to fold {variant} into {canonical}"))?;
                report.namespaces += 1;
            }
        }

        for blob in misplaced
            .iter()
            .filter(|blob| key_prefix(&blob.storage_path) == Some(variant))
        {
            // Only a row whose bytes are now where the row's spelling says is
            // rewritten; any other keeps the key that still works.
            let key = storage.blob_storage_key(owner, &repository.name, &blob.digest)?;
            if storage.has_object(&key).await?
                && rg_db::ops::oci_ops::set_blob_storage_path(db, blob.id, &key).await?
            {
                report.rows += 1;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blob_storage::{BlobStorage, LocalBlobStorage};
    use sea_orm::ConnectionTrait;
    use sha2::{Digest, Sha256};
    use std::sync::Arc;

    /// `Alice/MyRepo`, with an OCI repository row and nothing stored yet.
    async fn registry(
        dir: &std::path::Path,
    ) -> (DatabaseConnection, OciStorage, Arc<LocalBlobStorage>, i64) {
        let url = format!("sqlite://{}?mode=rwc", dir.join("oci.db").display());
        let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
            .await
            .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        for statement in [
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES(1, 'Alice', 'alice@example.com', 'x', 0, 1, '2024-01-01 00:00:00', '2024-01-01 00:00:00')",
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(1, 1, 'MyRepo', 0, 'main', 0, 0, '2024-01-01 00:00:00', '2024-01-01 00:00:00')",
        ] {
            db.execute_unprepared(statement).await.unwrap();
        }
        let oci_repo = rg_db::ops::oci_ops::find_or_create_repo(&db, 1, "Alice/MyRepo", 1)
            .await
            .unwrap();
        let backend = Arc::new(LocalBlobStorage::new(dir.join("blobs")));
        let storage = OciStorage::from_backend(backend.clone(), dir.join("uploads"), None);
        (db, storage, backend, oci_repo.id)
    }

    /// A blob as the pre-fix registry wrote it: bytes under the spelling the
    /// request used, and a row recording that key.
    async fn legacy_blob(
        db: &DatabaseConnection,
        storage: &OciStorage,
        oci_repo_id: i64,
        owner: &str,
        repo: &str,
        payload: &[u8],
    ) -> String {
        let digest = format!("sha256:{}", hex::encode(Sha256::digest(payload)));
        let key = storage
            .store_blob(owner, repo, &digest, payload)
            .await
            .unwrap();
        rg_db::ops::oci_ops::insert_blob(
            db,
            oci_repo_id,
            &digest,
            "application/octet-stream",
            payload.len() as i64,
            &key,
        )
        .await
        .unwrap();
        digest
    }

    async fn recorded_key(db: &DatabaseConnection, oci_repo_id: i64, digest: &str) -> String {
        rg_db::ops::oci_ops::find_blob(db, oci_repo_id, digest)
            .await
            .unwrap()
            .unwrap()
            .storage_path
    }

    /// The upgrade case: everything this repository holds was pushed as
    /// `alice/myrepo`, a manifest object included, and the row's spelling holds
    /// nothing. One fold puts it all where deletion and transfer look.
    #[tokio::test]
    async fn a_variant_namespace_moves_to_the_rows_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let (db, storage, backend, oci_repo_id) = registry(dir.path()).await;
        let digest = legacy_blob(&db, &storage, oci_repo_id, "alice", "myrepo", b"layer").await;
        storage
            .store_manifest(
                "alice",
                "myrepo",
                &format!("sha256:{}", hex::encode(Sha256::digest(b"{}"))),
                b"{}",
            )
            .await
            .unwrap();

        let report = fold_variant_namespaces(&db, &storage, dir.path()).await;

        assert_eq!(report.namespaces, 1, "{report:?}");
        assert_eq!(
            report.objects, 2,
            "the layer and the manifest object: {report:?}"
        );
        assert_eq!(report.rows, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(
            storage.read_blob("Alice", "MyRepo", &digest).await.unwrap(),
            b"layer"
        );
        assert_eq!(
            recorded_key(&db, oci_repo_id, &digest).await,
            storage
                .blob_storage_key("Alice", "MyRepo", &digest)
                .unwrap()
        );
        let left = backend
            .list(Some(
                &BlobKey::from_segments(["oci", "alice", "myrepo"]).unwrap(),
            ))
            .await
            .unwrap();
        assert!(left.is_empty(), "the variant prefix kept {left:?}");

        assert_eq!(
            fold_variant_namespaces(&db, &storage, dir.path()).await,
            FoldReport::default(),
            "a settled registry is a no-op on the next start"
        );
    }

    /// A rename to `.github` used to record the name as it is, which is no key
    /// at all: nothing can be stored there, and the bytes went to the encoded
    /// name. The row is pointed at them like any other (F66).
    #[tokio::test]
    async fn a_row_recording_an_unusable_key_is_pointed_at_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (db, storage, _backend, oci_repo_id) = registry(dir.path()).await;
        db.execute_unprepared("UPDATE repositories SET name = '.github' WHERE id = 1")
            .await
            .unwrap();
        let digest = legacy_blob(&db, &storage, oci_repo_id, "Alice", ".github", b"layer").await;
        let key = recorded_key(&db, oci_repo_id, &digest).await;
        let unusable = key.replace("%2Egithub", ".github");
        assert!(BlobKey::new(unusable.clone()).is_err(), "{unusable}");
        db.execute_unprepared(&format!("UPDATE oci_blob SET storage_path = '{unusable}'"))
            .await
            .unwrap();

        let report = fold_variant_namespaces(&db, &storage, dir.path()).await;

        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(report.rows, 1, "{report:?}");
        assert_eq!(recorded_key(&db, oci_repo_id, &digest).await, key);
    }

    /// `Alice/before` was renamed to `Alice/MyRepo` and its rows kept the old
    /// prefix, which a new repository then took. What is stored there is the new
    /// repository's, and correcting the first one must not carry it away.
    #[tokio::test]
    async fn a_prefix_another_repository_owns_is_not_moved() {
        let dir = tempfile::tempdir().unwrap();
        let (db, storage, _backend, oci_repo_id) = registry(dir.path()).await;
        let moved = legacy_blob(&db, &storage, oci_repo_id, "Alice", "MyRepo", b"moved").await;
        let key = recorded_key(&db, oci_repo_id, &moved).await;
        db.execute_unprepared(&format!(
            "UPDATE oci_blob SET storage_path = '{}'",
            key.replace("/MyRepo/", "/before/")
        ))
        .await
        .unwrap();
        db.execute_unprepared(
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(2, 1, 'before', 0, 'main', 0, 0, '2024-01-01 00:00:00', '2024-01-01 00:00:00')",
        )
        .await
        .unwrap();
        let newcomer = rg_db::ops::oci_ops::find_or_create_repo(&db, 2, "Alice/before", 1)
            .await
            .unwrap();
        let theirs = legacy_blob(&db, &storage, newcomer.id, "Alice", "before", b"theirs").await;

        let report = fold_variant_namespaces(&db, &storage, dir.path()).await;

        assert_eq!(
            (report.objects, report.rows, report.failed),
            (0, 1, 0),
            "{report:?}"
        );
        assert_eq!(recorded_key(&db, oci_repo_id, &moved).await, key);
        assert_eq!(
            storage.read_blob("Alice", "before", &theirs).await.unwrap(),
            b"theirs"
        );
    }

    /// Pushes kept arriving under both spellings: the row's spelling already
    /// holds objects, so the fold merges object by object, and a layer present
    /// under both spellings is kept once.
    #[tokio::test]
    async fn a_variant_namespace_merges_into_a_populated_one() {
        let dir = tempfile::tempdir().unwrap();
        let (db, storage, _backend, oci_repo_id) = registry(dir.path()).await;
        let shared = legacy_blob(&db, &storage, oci_repo_id, "alice", "myrepo", b"shared").await;
        let only_variant = legacy_blob(
            &db,
            &storage,
            oci_repo_id,
            "alice",
            "myrepo",
            b"only-variant",
        )
        .await;
        storage
            .store_blob("Alice", "MyRepo", &shared, b"shared")
            .await
            .unwrap();

        let report = fold_variant_namespaces(&db, &storage, dir.path()).await;

        assert_eq!(report.failed, 0, "{report:?}");
        assert_eq!(report.rows, 2, "{report:?}");
        for (digest, payload) in [
            (&shared, &b"shared"[..]),
            (&only_variant, &b"only-variant"[..]),
        ] {
            assert_eq!(
                storage.read_blob("Alice", "MyRepo", digest).await.unwrap(),
                payload
            );
            assert_eq!(
                recorded_key(&db, oci_repo_id, digest).await,
                storage.blob_storage_key("Alice", "MyRepo", digest).unwrap()
            );
        }
    }

    /// Until a fold has run — or where one failed — a pull under the row's
    /// spelling still finds a blob through the key its row recorded.
    #[tokio::test]
    async fn reads_fall_back_to_the_recorded_key() {
        let dir = tempfile::tempdir().unwrap();
        let (db, storage, _backend, oci_repo_id) = registry(dir.path()).await;
        let digest = legacy_blob(&db, &storage, oci_repo_id, "alice", "myrepo", b"layer").await;
        let recorded = recorded_key(&db, oci_repo_id, &digest).await;

        assert!(!storage
            .blob_exists("Alice", "MyRepo", &digest)
            .await
            .unwrap());
        assert!(storage
            .blob_exists_or_recorded("Alice", "MyRepo", &digest, Some(&recorded))
            .await
            .unwrap());
        assert_eq!(
            storage
                .read_blob_or_recorded("Alice", "MyRepo", &digest, Some(&recorded))
                .await
                .unwrap(),
            b"layer"
        );
        assert!(storage
            .blob_local_path_or_recorded("Alice", "MyRepo", &digest, Some(&recorded))
            .unwrap()
            .is_some());

        // The row narrows the spelling, never the object: a recorded key for
        // another digest is not followed.
        let other = format!("sha256:{}", hex::encode(Sha256::digest(b"other")));
        assert!(!storage
            .blob_exists_or_recorded("Alice", "MyRepo", &other, Some(&recorded))
            .await
            .unwrap());

        // A path from before there were keys names nothing once its file is gone.
        let hex = other.strip_prefix("sha256:").unwrap();
        let gone = dir.path().join("alice/myrepo/blobs/sha256").join(hex);
        let gone = gone.to_str().unwrap();
        assert!(BlobKey::new(gone).is_err(), "{gone}");
        assert!(!storage
            .blob_exists_or_recorded("Alice", "MyRepo", &other, Some(gone))
            .await
            .unwrap());
    }
}
