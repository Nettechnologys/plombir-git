//! OCI Registry database operations.
//!
//! Covers oci_repository, oci_manifest, oci_blob, oci_upload and
//! oci_publication_lease tables.

use crate::entities::{
    oci_blob, oci_manifest, oci_publication_lease, oci_repository, oci_tag, oci_upload,
};
use crate::exact;
use chrono::Utc;
use sea_orm::prelude::DateTimeUtc;
use sea_orm::sea_query::{Expr, OnConflict};
use sea_orm::*;

// ── OCI Repository ─────────────────────────────────────────

/// Find an OCI repository by Plombir Git repo_id.
pub async fn find_repo_by_id(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Option<oci_repository::Model>, DbErr> {
    use oci_repository::Entity as OciRepo;
    OciRepo::find()
        .filter(oci_repository::Column::RepoId.eq(repo_id))
        .one(db)
        .await
}

/// Repositories with OCI metadata, optionally restricted to one Git repository.
pub async fn list_repositories(
    db: &DatabaseConnection,
    repo_id: Option<i64>,
) -> Result<Vec<oci_repository::Model>, DbErr> {
    let mut query = oci_repository::Entity::find();
    if let Some(repo_id) = repo_id {
        query = query.filter(oci_repository::Column::RepoId.eq(repo_id));
    }
    query.all(db).await
}

/// Find an OCI repository row by its own id — the hop from an upload session,
/// which carries only `oci_repository_id`, back to the forge repository whose
/// storage budget governs it.
pub async fn find_repo_row_by_id(
    db: &DatabaseConnection,
    oci_repository_id: i64,
) -> Result<Option<oci_repository::Model>, DbErr> {
    oci_repository::Entity::find_by_id(oci_repository_id)
        .one(db)
        .await
}

/// Find or create an OCI repository.
#[allow(clippy::too_many_arguments)]
pub async fn find_or_create_repo(
    db: &DatabaseConnection,
    repo_id: i64,
    namespace: &str,
    owner_id: i64,
) -> Result<oci_repository::Model, DbErr> {
    use oci_repository::Entity as OciRepo;

    let find_existing = || {
        OciRepo::find()
            .filter(oci_repository::Column::RepoId.eq(repo_id))
            .filter(oci_repository::Column::Namespace.eq(namespace))
            .one(db)
    };
    if let Some(r) = find_existing().await? {
        return Ok(r);
    }
    let now = Utc::now();
    let m = oci_repository::ActiveModel {
        id: NotSet,
        repo_id: Set(repo_id),
        namespace: Set(namespace.to_string()),
        owner_id: Set(owner_id),
        is_public: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
    };
    OciRepo::insert(m)
        .on_conflict(
            OnConflict::columns([
                oci_repository::Column::RepoId,
                oci_repository::Column::Namespace,
            ])
            // MySQL needs a harmless assignment for its DO NOTHING polyfill;
            // PostgreSQL and SQLite emit DO NOTHING for this conflict target.
            .do_nothing_on([oci_repository::Column::Id])
            .to_owned(),
        )
        .try_insert()
        .exec(db)
        .await?;

    find_existing().await?.ok_or_else(|| {
        DbErr::Custom(format!(
            "OCI repository {namespace} was absent after conflict-safe creation"
        ))
    })
}

// ── OCI Manifest ────────────────────────────────────────────

/// Whether a content-addressed manifest row was created by this request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestInsertOutcome {
    Inserted,
    Existing,
}

#[allow(clippy::too_many_arguments)]
fn manifest_model(
    oci_repo_id: i64,
    digest: &str,
    media_type: &str,
    size: i64,
    manifest_json: &str,
    schema_version: i32,
) -> oci_manifest::ActiveModel {
    let now = Utc::now();
    oci_manifest::ActiveModel {
        id: NotSet,
        oci_repository_id: Set(oci_repo_id),
        digest: Set(digest.to_string()),
        media_type: Set(media_type.to_string()),
        size: Set(size),
        manifest_json: Set(manifest_json.to_string()),
        schema_version: Set(schema_version),
        created_at: Set(now),
        updated_at: Set(now),
    }
}

/// Find a manifest by digest.
pub async fn find_manifest_by_digest(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    digest: &str,
) -> Result<Option<oci_manifest::Model>, DbErr> {
    use oci_manifest::Entity as Manifest;
    Manifest::find()
        .filter(oci_manifest::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(oci_manifest::Column::Digest.eq(digest))
        .one(db)
        .await
}

/// Read a bounded page of manifest bodies. A repository can hold a large
/// number of 4 MiB manifests, so a collector must never materialize all.
pub async fn list_manifest_page<C: ConnectionTrait>(
    db: &C,
    oci_repo_id: i64,
    after_id: i64,
    limit: u64,
) -> Result<Vec<oci_manifest::Model>, DbErr> {
    oci_manifest::Entity::find()
        .filter(oci_manifest::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(oci_manifest::Column::Id.gt(after_id))
        .order_by_asc(oci_manifest::Column::Id)
        .limit(limit)
        .all(db)
        .await
}

/// Tags with their manifest rows for the package inventory.
pub async fn list_tagged_manifests(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    last: Option<&str>,
    limit: u64,
) -> Result<Vec<(oci_tag::Model, Option<oci_manifest::Model>)>, DbErr> {
    let mut query =
        oci_tag::Entity::find().filter(oci_tag::Column::OciRepositoryId.eq(oci_repo_id));
    if let Some(last) = last {
        query = query.filter(oci_tag::Column::Tag.gt(last));
    }
    query
        .find_also_related(oci_manifest::Entity)
        .order_by_asc(oci_tag::Column::Tag)
        .limit(limit)
        .all(db)
        .await
}

/// Find the tag row that names an image, inside one repository.
async fn find_tag<C: ConnectionTrait>(
    db: &C,
    oci_repo_id: i64,
    tag: &str,
) -> Result<Option<oci_tag::Model>, DbErr> {
    use oci_tag::Entity as Tag;
    Tag::find()
        .filter(oci_tag::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(exact::eq(
            db.get_database_backend(),
            oci_tag::Column::Tag,
            tag,
        ))
        .one(db)
        .await
}

/// Find the manifest a tag currently names.
///
/// Two reads rather than a join: the tag row is the mapping and the manifest
/// row is the image, and they are separate precisely so that several tags can
/// name one image (card_56f118bbe845).
pub async fn find_manifest_by_tag(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    tag: &str,
) -> Result<Option<oci_manifest::Model>, DbErr> {
    use oci_manifest::Entity as Manifest;
    let Some(named) = find_tag(db, oci_repo_id, tag).await? else {
        return Ok(None);
    };
    Manifest::find_by_id(named.oci_manifest_id).one(db).await
}

/// List tags for an OCI repository in the order used by marker pagination.
///
/// `limit` is the page size, and it is the database that applies it. Tagging
/// every commit is ordinary CI practice, so the number of tags grows with the
/// repository's age; reading the whole table to hand back one row would make
/// the cost of a page a function of that age rather than of what was asked
/// for, and `n` exists precisely so the client can bound it.
///
/// A caller that also needs the "there is a next page" signal asks for one row
/// more than it will serve: the surplus row *is* the signal, and it costs one
/// row instead of the whole tail.
pub async fn list_tags(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    last: Option<&str>,
    limit: Option<u64>,
) -> Result<Vec<String>, DbErr> {
    use oci_tag::Entity as Tag;
    let mut query = Tag::find().filter(oci_tag::Column::OciRepositoryId.eq(oci_repo_id));
    if let Some(last) = last {
        query = query.filter(oci_tag::Column::Tag.gt(last));
    }
    if let Some(limit) = limit {
        query = query.limit(limit);
    }
    let tags = query.order_by_asc(oci_tag::Column::Tag).all(db).await?;
    Ok(tags.into_iter().map(|named| named.tag).collect())
}

/// Remove a tag mapping. The manifest row is retained until a separate digest
/// deletion, since another tag or a multi-platform index may still name it.
/// `false` means the tag was already absent.
pub async fn delete_tag(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    tag: &str,
    audit: Option<&super::audit_log_ops::AuditEntry>,
) -> anyhow::Result<bool> {
    let transaction = db.begin().await?;
    let deleted = oci_tag::Entity::delete_many()
        .filter(oci_tag::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(exact::eq(
            db.get_database_backend(),
            oci_tag::Column::Tag,
            tag,
        ))
        .exec(&transaction)
        .await?
        .rows_affected
        > 0;
    if deleted {
        super::audit_log_ops::insert_with(&transaction, audit).await?;
    }
    crate::commit_transaction(transaction, "db: commit delete OCI tag").await?;
    Ok(deleted)
}

/// Remove a digest-addressed manifest and every tag that names it in one
/// transaction. Blob bytes are left for GC, which must re-check references
/// before retiring anything shared with another image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestDeleteOutcome {
    Deleted,
    Missing,
    ReferencedByIndex,
}

/// Remove the manifest `digest` with its tags, unless an index names it.
///
/// The caller holds the publication lease on the metadata of `oci_repo_id`, as
/// whoever publishes there does. On PostgreSQL and MySQL nothing in here keeps a
/// tag or an index from being added between the reads and the deletion.
pub async fn delete_manifest_by_digest(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    digest: &str,
    audit: Option<&super::audit_log_ops::AuditEntry>,
) -> anyhow::Result<ManifestDeleteOutcome> {
    let transaction = db.begin().await?;
    if ConnectionTrait::get_database_backend(&transaction) == DatabaseBackend::Sqlite {
        // Take the write lock before the first read. A transaction that has
        // read is refused it at once while anyone else writes, whatever
        // `busy_timeout` says (see `crate::contention`).
        oci_repository::Entity::update_many()
            .col_expr(
                oci_repository::Column::UpdatedAt,
                Expr::col(oci_repository::Column::UpdatedAt),
            )
            .filter(oci_repository::Column::Id.eq(oci_repo_id))
            .exec(&transaction)
            .await?;
    }
    let Some(manifest) = oci_manifest::Entity::find()
        .filter(oci_manifest::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(oci_manifest::Column::Digest.eq(digest))
        .one(&transaction)
        .await?
    else {
        transaction.rollback().await?;
        return Ok(ManifestDeleteOutcome::Missing);
    };
    // Build the index reference graph while the caller holds the repository
    // metadata lease. A child can have several parent indexes and its own tag.
    let mut nodes = std::collections::HashMap::new();
    let mut parents: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    let mut cursor = 0;
    loop {
        let page = list_manifest_page(&transaction, oci_repo_id, cursor, 10).await?;
        if page.is_empty() {
            break;
        }
        for parent in page {
            cursor = parent.id;
            let body: serde_json::Value =
                serde_json::from_str(&parent.manifest_json).map_err(|error| {
                    DbErr::Custom(format!(
                        "stored OCI manifest {} is malformed: {error}",
                        parent.digest
                    ))
                })?;
            let children: Vec<String> = body
                .get("manifests")
                .and_then(serde_json::Value::as_array)
                .map(|children| {
                    children
                        .iter()
                        .filter_map(|child| child.get("digest").and_then(serde_json::Value::as_str))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            for child in &children {
                parents
                    .entry(child.clone())
                    .or_default()
                    .insert(parent.digest.clone());
            }
            nodes.insert(parent.digest, (parent.id, children));
        }
    }
    if parents
        .get(digest)
        .is_some_and(|parents| !parents.is_empty())
    {
        transaction.rollback().await?;
        return Ok(ManifestDeleteOutcome::ReferencedByIndex);
    }
    let tagged: std::collections::HashSet<i64> = oci_tag::Entity::find()
        .filter(oci_tag::Column::OciRepositoryId.eq(oci_repo_id))
        .all(&transaction)
        .await?
        .into_iter()
        .map(|tag| tag.oci_manifest_id)
        .collect();
    let mut retired = std::collections::HashSet::from([digest.to_owned()]);
    let mut pending = std::collections::VecDeque::from([digest.to_owned()]);
    while let Some(parent) = pending.pop_front() {
        let Some((_, children)) = nodes.get(&parent) else {
            continue;
        };
        for child in children {
            let Some((child_id, _)) = nodes.get(child) else {
                continue;
            };
            if !retired.contains(child)
                && !tagged.contains(child_id)
                && parents
                    .get(child)
                    .is_some_and(|parents| parents.iter().all(|parent| retired.contains(parent)))
            {
                retired.insert(child.clone());
                pending.push_back(child.clone());
            }
        }
    }
    // Delete tags on the requested digest, then remove the entire now-unreachable
    // index subtree. Blob ownership is independently collected after the grace
    // period, and shared blobs are still retained by remaining manifests.
    oci_tag::Entity::delete_many()
        .filter(oci_tag::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(oci_tag::Column::OciManifestId.eq(manifest.id))
        .exec(&transaction)
        .await?;
    for retired_digest in retired {
        if let Some((id, _)) = nodes.get(&retired_digest) {
            oci_manifest::Entity::delete_by_id(*id)
                .exec(&transaction)
                .await?;
        }
    }
    super::audit_log_ops::insert_with(&transaction, audit).await?;
    crate::commit_transaction(transaction, "db: commit delete OCI manifest").await?;
    Ok(ManifestDeleteOutcome::Deleted)
}

/// Insert a digest-addressed manifest and claim its blob references exactly once.
///
/// A client retry or two concurrent PUTs can legitimately reach the unique
/// `(repository, digest)` key. The conflict is a successful no-op; only the
/// request that inserts the row claims the blobs. Keeping both in one
/// transaction is what makes a manifest row and the layers it names arrive
/// together — a row committed ahead of a failed claim is one every later retry
/// would mistake for a fully recorded image.
#[allow(clippy::too_many_arguments)]
pub async fn insert_digest_manifest(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    digest: &str,
    media_type: &str,
    size: i64,
    manifest_json: &str,
    schema_version: i32,
    referenced_blob_digests: &[String],
) -> anyhow::Result<ManifestInsertOutcome> {
    crate::contention::retry_transaction("record an OCI manifest", || {
        insert_digest_manifest_once(
            db,
            oci_repo_id,
            digest,
            media_type,
            size,
            manifest_json,
            schema_version,
            referenced_blob_digests,
        )
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_digest_manifest_once(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    digest: &str,
    media_type: &str,
    size: i64,
    manifest_json: &str,
    schema_version: i32,
    referenced_blob_digests: &[String],
) -> anyhow::Result<ManifestInsertOutcome> {
    use oci_manifest::Entity as Manifest;

    let transaction = db.begin().await?;
    let inserted = Manifest::insert(manifest_model(
        oci_repo_id,
        digest,
        media_type,
        size,
        manifest_json,
        schema_version,
    ))
    .on_conflict(
        OnConflict::columns([
            oci_manifest::Column::OciRepositoryId,
            oci_manifest::Column::Digest,
        ])
        .do_nothing_on([oci_manifest::Column::Id])
        .to_owned(),
    )
    .try_insert()
    .exec(&transaction)
    .await?;

    let outcome = match inserted {
        TryInsertResult::Inserted(_) => {
            claim_referenced_blobs(&transaction, oci_repo_id, referenced_blob_digests).await?;
            ManifestInsertOutcome::Inserted
        }
        TryInsertResult::Conflicted => ManifestInsertOutcome::Existing,
        TryInsertResult::Empty => {
            anyhow::bail!("digest manifest insert unexpectedly contained no values");
        }
    };

    crate::commit_transaction(transaction, "db: commit OCI manifest").await?;
    Ok(outcome)
}

/// Publish a manifest under a tag once, reporting whether the tag INSERT failed.
///
/// Two writes in one transaction, in this order:
///
/// 1. the image itself, keyed by `(repository, digest)`. The same bytes pushed
///    under a second name are the same row, so the conflict is settled inside
///    the statement rather than raised at the caller — that collision *is* the
///    ordinary `docker push $SHA && docker push latest` and used to answer 500.
/// 2. the name, keyed by `(repository, tag)`. The UPDATE comes first so an
///    existing tag is never deleted just to be replaced; only the INSERT that
///    follows an absent tag can race another first push, and only that path
///    needs the caller's UNIQUE-conflict classification.
///
/// A digest already present keeps the row it already has: the bytes decide the
/// media type, size and schema version, and re-tagging an image is not a
/// re-publication of it. Who ran *this* push is recorded by the caller in
/// `audit_log`, which is the half a column on this row could never hold — it
/// would have kept naming the first publisher forever (card_b70de2169bd6).
#[allow(clippy::too_many_arguments)]
async fn upsert_tag_manifest_once(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    tag: &str,
    new_digest: &str,
    new_media_type: &str,
    new_size: i64,
    new_manifest_json: &str,
    new_schema_version: i32,
    referenced_blob_digests: &[String],
) -> Result<oci_manifest::Model, (anyhow::Error, bool)> {
    use oci_manifest::Entity as Manifest;
    use oci_tag::Entity as Tag;

    let transaction = db.begin().await.map_err(|error| (error.into(), false))?;
    Manifest::insert(manifest_model(
        oci_repo_id,
        new_digest,
        new_media_type,
        new_size,
        new_manifest_json,
        new_schema_version,
    ))
    .on_conflict(
        OnConflict::columns([
            oci_manifest::Column::OciRepositoryId,
            oci_manifest::Column::Digest,
        ])
        .do_nothing_on([oci_manifest::Column::Id])
        .to_owned(),
    )
    .try_insert()
    .exec(&transaction)
    .await
    .map_err(|error| (error.into(), false))?;

    let manifest = Manifest::find()
        .filter(oci_manifest::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(oci_manifest::Column::Digest.eq(new_digest))
        .one(&transaction)
        .await
        .map_err(|error| (error.into(), false))?
        .ok_or_else(|| {
            (
                anyhow::anyhow!(
                    "OCI manifest {new_digest} was absent after conflict-safe insertion"
                ),
                false,
            )
        })?;

    let now = Utc::now();
    Tag::update_many()
        .col_expr(oci_tag::Column::OciManifestId, Expr::value(manifest.id))
        .col_expr(oci_tag::Column::UpdatedAt, Expr::value(now))
        .filter(oci_tag::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(exact::eq(
            db.get_database_backend(),
            oci_tag::Column::Tag,
            tag,
        ))
        .exec(&transaction)
        .await
        .map_err(|error| (error.into(), false))?;

    // `rows_affected` is not a presence test: MySQL reports zero when the tag
    // already named this image. Read back through this transaction so an
    // idempotent re-push does not fall into INSERT and collide with itself.
    let started_without_tag = find_tag(&transaction, oci_repo_id, tag)
        .await
        .map_err(|error| (error.into(), false))?
        .is_none();

    if started_without_tag {
        oci_tag::ActiveModel {
            id: NotSet,
            oci_repository_id: Set(oci_repo_id),
            tag: Set(tag.to_string()),
            oci_manifest_id: Set(manifest.id),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&transaction)
        .await
        .map_err(|error| (error.into(), true))?;
    }

    claim_referenced_blobs(&transaction, oci_repo_id, referenced_blob_digests)
        .await
        .map_err(|error| (error.into(), started_without_tag))?;

    crate::commit_transaction(transaction, "db: commit OCI tag")
        .await
        .map_err(|error| (error, started_without_tag))?;
    Ok(manifest)
}

/// Record a manifest and atomically point a tag at it.
///
/// The image insert, the tag replacement and the blob-reference claims are one
/// database transaction. A failed lookup must not be treated as an absent tag,
/// and a failed replacement must leave the old tag live rather than deleting it
/// before the new row can be written.
///
/// Concurrent first pushes need one extra recovery path.  If this transaction
/// read no tag and lost the INSERT to a UNIQUE constraint, only one key can
/// have been violated — the image itself resolves its conflict in-statement —
/// so a fresh tag lookup confirms what happened: a row at this tag means
/// another push won the race, and retrying gives this request normal
/// last-writer-wins semantics.  No tag row means something other than that race
/// failed the write, which must remain an error rather than a fabricated
/// success.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_tag_manifest(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    tag: &str,
    new_digest: &str,
    new_media_type: &str,
    new_size: i64,
    new_manifest_json: &str,
    new_schema_version: i32,
    referenced_blob_digests: &[String],
) -> anyhow::Result<oci_manifest::Model> {
    let write_once = || {
        upsert_tag_manifest_once(
            db,
            oci_repo_id,
            tag,
            new_digest,
            new_media_type,
            new_size,
            new_manifest_json,
            new_schema_version,
            referenced_blob_digests,
        )
    };

    match write_once().await {
        Ok(manifest) => Ok(manifest),
        Err((error, true)) if crate::is_unique_violation_anyhow(&error) => {
            // The failed transaction is gone before this query.  PostgreSQL
            // aborts a transaction after a constraint error, so re-reading in
            // it would turn a recoverable tag race into another database error.
            if find_tag(db, oci_repo_id, tag).await?.is_none() {
                return Err(error);
            }

            // A winner at the same tag proves this was the tag constraint.
            // The retry still has a complete transaction, so a failed
            // replacement cannot make the tag vanish.
            write_once().await.map_err(|(retry_error, _)| retry_error)
        }
        Err((error, _)) => Err(error),
    }
}

// ── OCI Blob ────────────────────────────────────────────────

/// The ids of `repo_id`'s OCI repositories, as a subquery the usage sums
/// filter on.
fn oci_repository_ids_of(repo_id: i64) -> sea_orm::sea_query::SelectStatement {
    oci_repository::Entity::find()
        .select_only()
        .column(oci_repository::Column::Id)
        .filter(oci_repository::Column::RepoId.eq(repo_id))
        .into_query()
}

/// How many manifests `repo_id` has stored, and how many bytes they declare.
pub async fn repo_manifest_usage(
    db: &DatabaseConnection,
    repo_id: i64,
) -> anyhow::Result<(u64, i64)> {
    super::aggregate::count_and_sum(
        db,
        oci_manifest::Entity::find().filter(
            oci_manifest::Column::OciRepositoryId.in_subquery(oci_repository_ids_of(repo_id)),
        ),
        oci_manifest::Column::Id,
        oci_manifest::Column::Size,
        "db: sum the OCI manifests of a repository",
    )
    .await
}

/// How many upload sessions `repo_id` has open, and how many bytes their
/// staging files hold by the offsets the sessions acknowledge.
///
/// Expired sessions count until the sweep removes them: their staging is on
/// the volume until then.
pub async fn repo_upload_usage(
    db: &DatabaseConnection,
    repo_id: i64,
) -> anyhow::Result<(u64, i64)> {
    super::aggregate::count_and_sum(
        db,
        oci_upload::Entity::find().filter(
            oci_upload::Column::OciRepositoryId.in_subquery(oci_repository_ids_of(repo_id)),
        ),
        oci_upload::Column::Id,
        oci_upload::Column::BytesUploaded,
        "db: sum the staged OCI uploads of a repository",
    )
    .await
}

/// The same of the uploads `account_id` has begun, in whatever repositories.
pub async fn account_upload_usage(
    db: &DatabaseConnection,
    account_id: i64,
) -> anyhow::Result<(u64, i64)> {
    super::aggregate::count_and_sum(
        db,
        oci_upload::Entity::find().filter(oci_upload::Column::AccountId.eq(account_id)),
        oci_upload::Column::Id,
        oci_upload::Column::BytesUploaded,
        "db: sum the staged OCI uploads of an account",
    )
    .await
}

/// The uploads `account_id` has begun and not finished, the oldest first.
pub async fn list_account_uploads(
    db: &DatabaseConnection,
    account_id: i64,
) -> Result<Vec<oci_upload::Model>, DbErr> {
    oci_upload::Entity::find()
        .filter(oci_upload::Column::AccountId.eq(account_id))
        .order_by_asc(oci_upload::Column::Id)
        .all(db)
        .await
}

/// How many blobs `repo_id` has stored, and how many bytes they declare.
pub async fn repo_blob_usage(db: &DatabaseConnection, repo_id: i64) -> anyhow::Result<(u64, i64)> {
    let oci_repository_ids = oci_repository_ids_of(repo_id);
    super::aggregate::count_and_sum(
        db,
        oci_blob::Entity::find()
            .filter(oci_blob::Column::OciRepositoryId.in_subquery(oci_repository_ids)),
        oci_blob::Column::Id,
        oci_blob::Column::Size,
        "db: sum the OCI blobs of a repository",
    )
    .await
}

/// Find a blob by digest.
pub async fn find_blob(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    digest: &str,
) -> Result<Option<oci_blob::Model>, DbErr> {
    use oci_blob::Entity as Blob;
    Blob::find()
        .filter(oci_blob::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(oci_blob::Column::Digest.eq(digest))
        .one(db)
        .await
}

/// Mature blobs are candidates only; the caller must re-check every manifest
/// after taking the repository metadata lease before deleting one.
pub async fn list_mature_blobs(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    before: DateTimeUtc,
) -> Result<Vec<oci_blob::Model>, DbErr> {
    oci_blob::Entity::find()
        .filter(oci_blob::Column::OciRepositoryId.eq(oci_repo_id))
        .filter(oci_blob::Column::CreatedAt.lt(before))
        .all(db)
        .await
}

/// Every blob row of one OCI repository, for the startup pass that folds
/// blobs stored under another spelling of its namespace into the row's own, and
/// for the collector of bytes that no row names.
pub async fn list_blobs(
    db: &DatabaseConnection,
    oci_repo_id: i64,
) -> Result<Vec<oci_blob::Model>, DbErr> {
    oci_blob::Entity::find()
        .filter(oci_blob::Column::OciRepositoryId.eq(oci_repo_id))
        .order_by_asc(oci_blob::Column::Id)
        .all(db)
        .await
}

/// Point a blob row at the key its bytes live under now. Keyed by id, so the
/// write cannot reach another row whatever the collation thinks of the old key.
pub async fn set_blob_storage_path(
    db: &DatabaseConnection,
    id: i64,
    storage_path: &str,
) -> Result<bool, DbErr> {
    Ok(oci_blob::Entity::update_many()
        .col_expr(
            oci_blob::Column::StoragePath,
            Expr::value(storage_path.to_string()),
        )
        .filter(oci_blob::Column::Id.eq(id))
        .exec(db)
        .await?
        .rows_affected
        > 0)
}

/// Delete a blob row that is still as old as [`list_mature_blobs`] found it. One
/// that was renewed since stays, and the answer is `false`.
pub async fn delete_mature_blob(
    db: &DatabaseConnection,
    id: i64,
    before: DateTimeUtc,
) -> Result<bool, DbErr> {
    Ok(oci_blob::Entity::delete_many()
        .filter(oci_blob::Column::Id.eq(id))
        .filter(oci_blob::Column::CreatedAt.lt(before))
        .exec(db)
        .await?
        .rows_affected
        > 0)
}

/// Make a blob as new as one pushed now, as [`insert_blob`] does for one that is
/// pushed again. `false` when the row is gone.
pub async fn renew_blob(db: &DatabaseConnection, id: i64) -> Result<bool, DbErr> {
    Ok(oci_blob::Entity::update_many()
        .col_expr(oci_blob::Column::CreatedAt, Expr::value(Utc::now()))
        .filter(oci_blob::Column::Id.eq(id))
        .exec(db)
        .await?
        .rows_affected
        > 0)
}

/// Insert a blob record, or make the one this repository has for the digest as
/// new as this push: the image that needs it comes next, and the collector takes
/// what no image has needed for a day.
///
/// OCI blob uploads are content-addressed and idempotent: a client retry or two
/// concurrent finalizers can legitimately reach this write for the same
/// `(repository, digest)`. Keep that conflict inside the statement so both
/// requests succeed atomically; every other database failure still propagates.
pub async fn insert_blob(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    digest: &str,
    media_type: &str,
    size: i64,
    storage_path: &str,
) -> anyhow::Result<()> {
    let now = Utc::now();
    let m = oci_blob::ActiveModel {
        id: NotSet,
        oci_repository_id: Set(oci_repo_id),
        digest: Set(digest.to_string()),
        media_type: Set(media_type.to_string()),
        size: Set(size),
        storage_path: Set(storage_path.to_string()),
        created_at: Set(now),
    };
    crate::contention::retry_transaction("record an OCI blob", || insert_blob_once(db, m.clone()))
        .await
}

async fn insert_blob_once(db: &DatabaseConnection, m: oci_blob::ActiveModel) -> anyhow::Result<()> {
    let transaction = db.begin().await?;
    oci_blob::Entity::insert(m)
        .on_conflict(
            OnConflict::columns([oci_blob::Column::OciRepositoryId, oci_blob::Column::Digest])
                .update_column(oci_blob::Column::CreatedAt)
                .to_owned(),
        )
        .exec_without_returning(&transaction)
        .await?;
    crate::commit_transaction(transaction, "db: commit OCI blob").await
}

/// Prove, inside the caller's transaction, that this repository owns every blob
/// the manifest about to be committed references.
///
/// A manifest whose layers are missing is an image that pulls a 404 for one of
/// its own parts, and the client that pushed it is long gone by the time anyone
/// finds out — so the push has to fail while it can still be retried. Both
/// manifest writers claim through here, so the digest-addressed path and the
/// tagged path cannot disagree about what a valid manifest is.
///
/// This used to be a side effect of bumping `oci_blob.ref_count`, a counter no
/// reader ever had: the registry exposes no delete of any kind, so a reference
/// could never be released and nothing collected the blobs (card_e9b4da7bf8ca).
/// The column is gone; the guarantee it was accidentally providing is not.
///
/// The claim is a read, which is enough while nothing can delete a blob row.
/// Whoever adds the first delete path owes this call a row lock — otherwise a
/// collector can remove a layer between this check and the commit that depends
/// on it.
async fn claim_referenced_blobs<C: ConnectionTrait>(
    txn: &C,
    oci_repo_id: i64,
    referenced_blob_digests: &[String],
) -> Result<(), DbErr> {
    use oci_blob::Entity as Blob;
    for blob_digest in referenced_blob_digests {
        let present = Blob::find()
            .filter(oci_blob::Column::OciRepositoryId.eq(oci_repo_id))
            .filter(oci_blob::Column::Digest.eq(blob_digest))
            .count(txn)
            .await?;
        if present != 1 {
            return Err(DbErr::Custom(format!(
                "referenced OCI blob {blob_digest} is missing from repository {oci_repo_id}"
            )));
        }
    }
    Ok(())
}

// ── OCI Upload ──────────────────────────────────────────────

/// Create a new upload session.
///
/// `digest` is born `NULL` and stays that way: finalizing a push writes the
/// digest onto the `oci_blob` row and drops the session, so the session's own
/// column is never filled in. It used to have a writer — `complete_upload`,
/// which had no callers and matched on the uuid alone, i.e. the one primitive
/// left that could rewrite another repository's session (card_07c571dfdf95).
/// Nothing reads the column either, so the writer was removed rather than
/// given the `oci_repo_id` its neighbours take.
pub async fn create_upload(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    account_id: Option<i64>,
    uuid: &str,
    upload_path: &str,
) -> Result<oci_upload::Model, DbErr> {
    let now = Utc::now();
    let expires = now + chrono::Duration::hours(24);
    let m = oci_upload::ActiveModel {
        id: NotSet,
        oci_repository_id: Set(oci_repo_id),
        account_id: Set(account_id),
        uuid: Set(uuid.to_string()),
        digest: Set(None),
        bytes_uploaded: Set(0),
        upload_path: Set(upload_path.to_string()),
        created_at: Set(now),
        expires_at: Set(expires),
    };
    m.insert(db).await
}

/// Find an upload by UUID.
pub async fn find_upload(
    db: &DatabaseConnection,
    uuid: &str,
) -> Result<Option<oci_upload::Model>, DbErr> {
    use oci_upload::Entity as Upload;
    Upload::find()
        .filter(oci_upload::Column::Uuid.eq(uuid))
        .one(db)
        .await
}

/// Update upload progress of a session **inside** `oci_repo_id`.
///
/// The uuid is instance-wide while the caller of the HTTP layer was only ever
/// admitted to one `{owner}/{repo}`, so the repository is part of the `WHERE`
/// rather than an argument the caller may forget: an update filtered on the
/// uuid alone rewrote another repository's session offset, and the victim's
/// client resumed its push from a position nobody agreed on.
///
/// Returns the number of rows written, so a caller that matched nothing learns
/// it instead of reading `Ok(())` as "recorded".
pub async fn update_upload_progress(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    uuid: &str,
    bytes_uploaded: i64,
) -> Result<u64, DbErr> {
    use oci_upload::Entity as Upload;
    let result = Upload::update_many()
        .col_expr(
            oci_upload::Column::BytesUploaded,
            Expr::value(bytes_uploaded),
        )
        .filter(oci_upload::Column::Uuid.eq(uuid))
        .filter(oci_upload::Column::OciRepositoryId.eq(oci_repo_id))
        .exec(db)
        .await?;
    Ok(result.rows_affected)
}

/// Delete an upload session **inside** `oci_repo_id`.
///
/// Same reason as [`update_upload_progress`]: finalizing a push ends with the
/// session row being dropped, and a delete keyed on the instance-wide uuid
/// alone dropped whichever repository's session happened to carry it.
pub async fn delete_upload(
    db: &DatabaseConnection,
    oci_repo_id: i64,
    uuid: &str,
) -> Result<u64, DbErr> {
    use oci_upload::Entity as Upload;
    let result = Upload::delete_many()
        .filter(oci_upload::Column::Uuid.eq(uuid))
        .filter(oci_upload::Column::OciRepositoryId.eq(oci_repo_id))
        .exec(db)
        .await?;
    Ok(result.rows_affected)
}

/// Upload sessions whose 24h TTL has passed, each with the repository it
/// belongs to.
///
/// Returns rows rather than deleting them, and that is the whole point. The
/// predecessor was a bulk `DELETE ... WHERE expires_at < now` — which nobody
/// ever called, and which would have been wrong if they had: an abandoned
/// `docker push` leaves both a row and a staging directory of already-uploaded
/// layer bytes, and dropping the row first strands the bytes with nothing left
/// in the database that names them (card_487dc1247247). The sweep needs the
/// `oci_repository` beside each row because the staging path is keyed by
/// `{owner}/{repo}/{uuid}`, not by the row's id.
pub async fn list_expired_uploads(
    db: &DatabaseConnection,
) -> Result<Vec<(oci_upload::Model, oci_repository::Model)>, DbErr> {
    use oci_repository::Entity as OciRepo;
    use oci_upload::Entity as Upload;

    let expired = Upload::find()
        .filter(oci_upload::Column::ExpiresAt.lt(Utc::now()))
        .order_by_asc(oci_upload::Column::Id)
        .all(db)
        .await?;

    let mut rows = Vec::with_capacity(expired.len());
    for upload in expired {
        // A session whose repository row is gone is skipped rather than
        // reported: the repository deletion already retired the whole
        // `oci-uploads/{owner}/{repo}` directory, chunks in flight included,
        // so there is no path left to build and nothing left to remove.
        if let Some(repository) = OciRepo::find_by_id(upload.oci_repository_id)
            .one(db)
            .await?
        {
            rows.push((upload, repository));
        }
    }
    Ok(rows)
}

// ── OCI publication lease ───────────────────────────────────

/// Outcome of a bid for the publication lease over one storage key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicationLeaseBid {
    /// Nobody held the key; it is now held by the bidding token.
    Granted,
    /// The previous holder's lease had expired and was taken over. Expiry is a
    /// guess about a dead process, not a fact — the old holder may still be
    /// running, so a taker cannot claim exclusivity over the stored bytes.
    TakenOver,
    /// Another request holds a live lease. The caller polls.
    Busy,
}

/// Bid for the exclusive right to publish the bytes under one storage key.
///
/// The key is content-addressed and stable, so blob storage cannot tell two
/// concurrent first publications apart — `exists` answers the same for the
/// request that wrote the bytes and the request that merely found them. This
/// row is the arbiter instead, and it arbitrates across processes because the
/// winner is decided by the database.
///
/// Claiming is an insert rather than an update: unlike an LFS object, an OCI
/// blob has no row of its own until the publication it is protecting has
/// already succeeded. The unique key on `storage_key` makes exactly one
/// concurrent inserter the holder, and the conflict is resolved inside the
/// statement so the losers never have to recognise a driver's duplicate-key
/// error — the same reason [`insert_blob`] handles its conflict this way.
pub async fn bid_for_publication_lease(
    db: &DatabaseConnection,
    storage_key: &str,
    token: &str,
    stale_before: DateTimeUtc,
) -> Result<PublicationLeaseBid, DbErr> {
    use oci_publication_lease::Entity as Lease;
    let now = Utc::now();

    Lease::insert(oci_publication_lease::ActiveModel {
        id: NotSet,
        storage_key: Set(storage_key.to_string()),
        token: Set(token.to_string()),
        since: Set(now),
    })
    .on_conflict(
        OnConflict::column(oci_publication_lease::Column::StorageKey)
            // MySQL has no conflict target and needs a harmless assignment as
            // its DO NOTHING polyfill. PostgreSQL and SQLite emit DO NOTHING
            // for the column above.
            .do_nothing_on([oci_publication_lease::Column::Id])
            .to_owned(),
    )
    .exec_without_returning(db)
    .await?;

    // Whether the insert above landed is not something every backend will say,
    // so ask the row who holds it.
    let Some(held) = Lease::find()
        .filter(oci_publication_lease::Column::StorageKey.eq(storage_key))
        .one(db)
        .await?
    else {
        // The holder released between the insert and this read, taking the row
        // with it. The key is free but this token does not hold it, and saying
        // otherwise would hand out a lease nothing records — the caller bids
        // again.
        return Ok(PublicationLeaseBid::Busy);
    };
    if held.token == token {
        return Ok(PublicationLeaseBid::Granted);
    }

    // Someone else holds it. Only an expired hold may be taken over, and only
    // from the exact holder this read saw: filtering on the old token is what
    // keeps two waiters from both believing they took over the same lease.
    let taken_over = Lease::update_many()
        .col_expr(oci_publication_lease::Column::Token, Expr::value(token))
        .col_expr(oci_publication_lease::Column::Since, Expr::value(now))
        .filter(oci_publication_lease::Column::StorageKey.eq(storage_key))
        .filter(oci_publication_lease::Column::Token.eq(held.token))
        .filter(oci_publication_lease::Column::Since.lt(stale_before))
        .exec(db)
        .await?;
    if taken_over.rows_affected > 0 {
        return Ok(PublicationLeaseBid::TakenOver);
    }

    Ok(PublicationLeaseBid::Busy)
}

/// Let a publication lease run from now on again. Returns whether this token
/// still held it: once it was taken over, or given back, there is nothing to
/// prolong.
pub async fn renew_publication_lease(
    db: &DatabaseConnection,
    storage_key: &str,
    token: &str,
) -> Result<bool, DbErr> {
    use oci_publication_lease::Entity as Lease;
    let renewed = Lease::update_many()
        .col_expr(
            oci_publication_lease::Column::Since,
            Expr::value(Utc::now()),
        )
        .filter(oci_publication_lease::Column::StorageKey.eq(storage_key))
        .filter(oci_publication_lease::Column::Token.eq(token))
        .exec(db)
        .await?;
    Ok(renewed.rows_affected > 0)
}

/// Release a publication lease. Returns whether this token still held it —
/// `false` means the lease had already been taken over, which is exactly the
/// case where the holder must not assume its stored bytes are still its own.
pub async fn release_publication_lease(
    db: &DatabaseConnection,
    storage_key: &str,
    token: &str,
) -> Result<bool, DbErr> {
    use oci_publication_lease::Entity as Lease;
    let released = Lease::delete_many()
        .filter(oci_publication_lease::Column::StorageKey.eq(storage_key))
        .filter(oci_publication_lease::Column::Token.eq(token))
        .exec(db)
        .await?;
    Ok(released.rows_affected > 0)
}
