use crate::api::access_audit::{grant_actor, record_grant};
use crate::api::repo_access::RepoAdmin;
use crate::{error::AppError, AppState};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use rg_core::deletion_recovery::{row_deletion, RowDeletion};
use rg_core::operation_lock::{self, OperationLock, Subject};
use rg_core::package_registry::oci::PublicationLease;
use rg_db::entities::{
    artifact::Entity as ArtifactRow, ci_cache_entry, oci_repository,
    repository::Entity as Repository,
};
use rg_db::ops::ci_retention_ops::MAX_RETENTION_DAYS;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path as FsPath, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
pub struct RetentionPolicyResponse {
    pub artifact_retention_days: i32,
    pub cache_retention_days: i32,
    /// For how many days after its end a job keeps its log, if the repository has
    /// chosen that.
    pub log_retention_days: Option<i32>,
    /// What holds for logs while `log_retention_days` is null: the setting of the
    /// server. Null here too when logs are kept for good.
    pub default_log_retention_days: Option<i32>,
}

impl RetentionPolicyResponse {
    fn of(policy: rg_db::entities::ci_retention_policy::Model, state: &AppState) -> Self {
        Self {
            artifact_retention_days: policy.artifact_retention_days,
            cache_retention_days: policy.cache_retention_days,
            log_retention_days: policy.log_retention_days,
            default_log_retention_days: state.storage_limits.ci_log_retention_days,
        }
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RetentionPolicyRequest {
    pub artifact_retention_days: i32,
    pub cache_retention_days: i32,
    /// Null goes back to the setting of the server; absent leaves it as it is.
    #[serde(default, deserialize_with = "crate::api::clearable::double_option")]
    pub log_retention_days: Option<Option<i32>>,
}
#[derive(Debug, Default, Serialize, ToSchema)]
pub struct CleanupResponse {
    pub artifacts_deleted: u64,
    pub caches_deleted: u64,
    /// The jobs whose logs were deleted because they are older than the repository
    /// keeps them.
    pub logs_deleted: u64,
    /// Abandoned OCI blob-upload sessions whose 24h TTL has passed. Not a CI
    /// artifact, but it is the same question — storage whose retention window
    /// closed — and this is the pass that already asks it hourly.
    pub oci_uploads_deleted: u64,
    pub oci_blobs_deleted: u64,
    pub oci_orphan_objects_deleted: u64,
    pub failures: u64,
}

#[utoipa::path(get, path = "/repos/{owner}/{name}/actions/retention", tag = "CI/CD", responses((status = 200, body = RetentionPolicyResponse)))]
pub async fn get_policy(
    State(state): State<AppState>,
    Path((_, _)): Path<(String, String)>,
    RepoAdmin { repo, .. }: RepoAdmin,
) -> impl IntoResponse {
    match rg_db::ops::ci_retention_ops::get_policy(&state.db, repo.id).await {
        Ok(policy) => Json(RetentionPolicyResponse::of(policy, &state)).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(
    put,
    path = "/repos/{owner}/{name}/actions/retention",
    tag = "CI/CD",
    request_body = RetentionPolicyRequest,
    responses(
        (status = 200, body = RetentionPolicyResponse),
        (status = 404, description = "Repository disappeared while saving the policy")
    )
)]
pub async fn update_policy(
    State(state): State<AppState>,
    Path((owner, _)): Path<(String, String)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    headers: HeaderMap,
    Json(body): Json<RetentionPolicyRequest>,
) -> impl IntoResponse {
    let days = [body.artifact_retention_days, body.cache_retention_days];
    let days = days.into_iter().chain(body.log_retention_days.flatten());
    if days
        .into_iter()
        .any(|days| !(1..=MAX_RETENTION_DAYS).contains(&days))
    {
        return AppError::bad_request(format!(
            "retention days must be between 1 and {MAX_RETENTION_DAYS}"
        ))
        .into_response();
    }
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    match rg_db::ops::ci_retention_ops::upsert_policy(
        &state.db,
        Some(actor_id),
        repo.id,
        body.artifact_retention_days,
        body.cache_retention_days,
        body.log_retention_days,
    )
    .await
    {
        Ok(Some(saved)) => {
            let days = |policy: &rg_db::entities::ci_retention_policy::Model| {
                serde_json::json!({
                    "artifact_retention_days": policy.artifact_retention_days,
                    "cache_retention_days": policy.cache_retention_days,
                    "log_retention_days": policy.log_retention_days,
                })
            };
            record_grant(
                &state,
                &audit_actor,
                "repo.set_ci_retention",
                &owner,
                &repo,
                &headers,
                serde_json::json!({ "from": days(&saved.was), "to": days(&saved.is) }),
            )
            .await;
            Json(RetentionPolicyResponse::of(saved.is, &state)).into_response()
        }
        Ok(None) => AppError::from(rg_core::error::not_found("repository")).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

#[utoipa::path(delete, path = "/repos/{owner}/{name}/actions/retention/expired", tag = "CI/CD", responses((status = 200, body = CleanupResponse)))]
pub async fn cleanup(
    State(state): State<AppState>,
    Path((owner, _)): Path<(String, String)>,
    RepoAdmin { repo, actor_id }: RepoAdmin,
    headers: HeaderMap,
) -> impl IntoResponse {
    let audit_actor = match grant_actor(&state, actor_id).await {
        Ok(actor) => actor,
        Err(error) => return error.into_response(),
    };
    let mut summary = CleanupResponse::default();
    let result = clean_up(&state, Some(repo.id), &mut summary).await;
    let mut details = serde_json::json!(summary);
    if result.is_err() {
        details["failed"] = true.into();
    }
    record_grant(
        &state,
        &audit_actor,
        "repo.clean_ci_storage",
        &owner,
        &repo,
        &headers,
        details,
    )
    .await;
    match result {
        Ok(()) => (StatusCode::OK, Json(summary)).into_response(),
        Err(error) => AppError::from(error).into_response(),
    }
}

/// Delete what is kept no longer: of one repository, or of all of them. A server that
/// is told to stop ends the pass after what it is deleting then; the next pass goes on
/// from there.
pub async fn cleanup_expired_storage(
    state: &AppState,
    repo_filter: Option<i64>,
) -> anyhow::Result<CleanupResponse> {
    let mut summary = CleanupResponse::default();
    clean_up(state, repo_filter, &mut summary).await?;
    Ok(summary)
}

/// [`cleanup_expired_storage`] that has said in `summary` what it deleted even if it
/// fails after that.
async fn clean_up(
    state: &AppState,
    repo_filter: Option<i64>,
    summary: &mut CleanupResponse,
) -> anyhow::Result<()> {
    for artifact in rg_db::ops::artifact_ops::list_expired(&state.db).await? {
        if state.stopping.is_cancelled() {
            return Ok(());
        }
        if let Some(repo_id) = repo_filter {
            if artifact_repo_id(state, artifact.job_id).await? != Some(repo_id) {
                continue;
            }
        }
        rg_core::storage_work::recorded(delete_expired_artifact(state, &artifact, summary)).await;
    }
    for cache in rg_db::ops::ci_retention_ops::list_expired_cache(&state.db).await? {
        if state.stopping.is_cancelled() {
            return Ok(());
        }
        if repo_filter.is_some_and(|repo_id| repo_id != cache.repo_id) {
            continue;
        }
        rg_core::storage_work::recorded(delete_expired_cache(state, &cache, summary)).await;
    }

    // Abandoned `docker push` sessions. `create_upload` has always stamped a
    // 24h `expires_at`, and until now nothing ever read it: a dropped
    // connection left both the `oci_upload` row and a staging directory holding
    // every layer byte already sent, and the disk leaked by exactly that much
    // forever (card_487dc1247247). This is the same sweep the CI retention
    // already runs, on the same schedule and behind the same route, because a
    // second scheduler for one more TTL is how the first one stops being the
    // place anybody looks.
    for (upload, oci_repo) in rg_db::ops::oci_ops::list_expired_uploads(&state.db).await? {
        if state.stopping.is_cancelled() {
            return Ok(());
        }
        // `oci_repository.repo_id` is the Plombir Git repository id, so the routed
        // per-repository cleanup filters on it directly — no second lookup that
        // could resolve differently from the one the row was written with.
        if repo_filter.is_some_and(|repo_id| repo_id != oci_repo.repo_id) {
            continue;
        }
        let Some((lock, oci_repo)) = keep_registry_in_place(state, &oci_repo, summary).await else {
            continue;
        };
        // The namespace column is `{owner}/{repo}` — the same string the push
        // built its staging path from. Splitting it is deliberate: deriving
        // `owner` and `repo` from anywhere else risks a path that points at
        // nothing, and `delete_upload` tolerates an absent directory (it has to,
        // so a retry is free), so a wrong path would report success and leave
        // the bytes exactly where they were.
        let Some((owner, repo)) = oci_repo.namespace.split_once('/') else {
            summary.failures += 1;
            tracing::error!(
                upload_uuid = %upload.uuid,
                namespace = %oci_repo.namespace,
                "expired OCI upload session kept: its repository namespace is not owner/repo, so \
                 the staging path cannot be built"
            );
            continue;
        };

        // Bytes first, row second, and the order is the whole argument. There is
        // nothing to compensate here — the session is dead either way — so the
        // only question is which failure is recoverable. A directory that will
        // not delete leaves the row, and the next pass tries again; a row
        // deleted ahead of the directory leaves bytes nothing in the database
        // names, and no pass ever comes back for them.
        let deletion = state.oci_storage.delete_upload(owner, repo, &upload.uuid);
        if let Err(error) = lock.scope(deletion).await {
            summary.failures += 1;
            tracing::error!(
                upload_uuid = %upload.uuid,
                repo_id = oci_repo.repo_id,
                error = %format!("{error:#}"),
                "expired OCI upload session kept: its staged chunks could not be removed, and dropping the row would strand them"
            );
            continue;
        }
        if let Err(error) =
            rg_db::ops::oci_ops::delete_upload(&state.db, upload.oci_repository_id, &upload.uuid)
                .await
        {
            summary.failures += 1;
            tracing::error!(
                upload_uuid = %upload.uuid,
                repo_id = oci_repo.repo_id,
                error = %format!("{error:#}"),
                "expired OCI upload session: its chunks are gone but the row remains, and the next pass will retry"
            );
            continue;
        }
        summary.oci_uploads_deleted += 1;
    }

    // Deleting a manifest retires metadata immediately, but shared layers are
    // collected only after a grace period. Repository metadata writers use the
    // same lease, and each object gets its publication lease before deletion.
    for oci_repo in rg_db::ops::oci_ops::list_repositories(&state.db, repo_filter).await? {
        if state.stopping.is_cancelled() {
            return Ok(());
        }
        let Some((lock, oci_repo)) = keep_registry_in_place(state, &oci_repo, summary).await else {
            continue;
        };
        let Some((owner, repo)) = oci_repo.namespace.split_once('/') else {
            summary.failures += 1;
            tracing::error!(namespace = %oci_repo.namespace, "OCI GC skipped malformed namespace");
            continue;
        };
        let result = lock
            .scope(cleanup_oci_repository(state, &oci_repo, owner, repo))
            .await;
        match result {
            Ok((blobs, orphans)) => {
                summary.oci_blobs_deleted += blobs;
                summary.oci_orphan_objects_deleted += orphans;
            }
            Err(error) => {
                summary.failures += 1;
                tracing::error!(repo_id = oci_repo.repo_id, error = %format!("{error:#}"), "OCI GC failed for repository");
            }
        }
    }

    // Last, because there can be many of them the first time.
    if let Err(error) = delete_old_logs(state, repo_filter, summary).await {
        summary.failures += 1;
        tracing::error!(error = %format!("{error:#}"), "could not go through the old job logs");
    }

    Ok(())
}

/// Delete the logs of the jobs that finished longer ago than their repository, or
/// else the server, keeps logs. Nothing where neither says for how long.
async fn delete_old_logs(
    state: &AppState,
    repo_filter: Option<i64>,
    summary: &mut CleanupResponse,
) -> anyhow::Result<()> {
    use rg_db::ops::ci_log_retention_ops as logs;

    let of_the_server = state.storage_limits.ci_log_retention_days;
    let chosen = logs::chosen_days(&state.db).await?;
    if of_the_server.is_none() && chosen.is_empty() {
        return Ok(());
    }
    let stopped = || state.stopping.is_cancelled();
    // Without a word of the server there is no need to look at the others.
    let these: Option<Vec<i64>> = match (repo_filter, of_the_server) {
        (Some(repo_id), _) => Some(vec![repo_id]),
        (None, None) => Some(chosen.keys().copied().collect()),
        (None, Some(_)) => None,
    };
    if let Some(these) = these {
        for repo_id in these {
            if let Some(days) = chosen.get(&repo_id).copied().or(of_the_server) {
                logs::name_repositories(&state.db, Some(repo_id), stopped).await?;
                delete_logs_older_than(state, repo_id, days, summary).await?;
            }
        }
        return Ok(());
    }
    logs::name_repositories(&state.db, None, stopped).await?;
    let mut last = 0;
    while let Some(repo_id) = logs::next_repository(&state.db, last).await? {
        last = repo_id;
        if let Some(days) = chosen.get(&repo_id).copied().or(of_the_server) {
            delete_logs_older_than(state, repo_id, days, summary).await?;
        }
    }
    Ok(())
}

async fn delete_logs_older_than(
    state: &AppState,
    repo_id: i64,
    days: i32,
    summary: &mut CleanupResponse,
) -> anyhow::Result<()> {
    use rg_db::ops::ci_log_retention_ops as logs;
    const JOBS_AT_ONCE: u64 = 100;

    let before = chrono::Utc::now().naive_utc() - chrono::Duration::days(i64::from(days));
    let stopped = || state.stopping.is_cancelled();
    let mut last = None;
    while !stopped() {
        let due = logs::due_logs(&state.db, repo_id, before, last, JOBS_AT_ONCE).await?;
        let Some(end) = due.last().copied() else {
            return Ok(());
        };
        for job in due {
            if stopped() {
                return Ok(());
            }
            match logs::remove_log(&state.db, job.id, before, stopped).await {
                Ok(removed) => summary.logs_deleted += u64::from(removed),
                Err(error) => {
                    summary.failures += 1;
                    tracing::error!(
                        job_id = job.id,
                        repo_id,
                        error = %format!("{error:#}"),
                        "an old job log was kept: it could not be deleted"
                    );
                }
            }
        }
        last = Some(end);
    }
    Ok(())
}

async fn delete_expired_artifact(
    state: &AppState,
    artifact: &rg_db::entities::artifact::Model,
    summary: &mut CleanupResponse,
) {
    // An expired artifact is deleted the same reversible way the routed
    // DELETE deletes one: bytes out of the live namespace first, metadata
    // second, tombstone last. A sweep is where the unreversible order hurts
    // most — nobody is watching the response, so a metadata failure after a
    // successful unlink would leave a row advertising bytes this loop
    // destroyed, and the next pass would report the same artifact again.
    let staging = match crate::api::artifacts::ArtifactDeletionStaging::prepare(
        state,
        artifact.id,
        &artifact.file_path,
    )
    .await
    {
        Ok(staging) => staging,
        Err(error) => {
            summary.failures += 1;
            tracing::error!(
                artifact_id = artifact.id,
                error = %format!("{error:#}"),
                "refused to clean expired artifact"
            );
            return;
        }
    };

    let answer = rg_db::ops::artifact_ops::delete_by_id(&state.db, artifact.id).await;
    let deleted = match row_deletion::<ArtifactRow>(&state.db, artifact.id, answer).await {
        RowDeletion::Deleted(deleted) => deleted,
        // Said by `row_deletion`; the bytes wait where they are.
        RowDeletion::Undecided(_) => {
            summary.failures += 1;
            return;
        }
        RowDeletion::Refused(error) => {
            staging.restore(state).await;
            summary.failures += 1;
            tracing::error!(
                artifact_id = artifact.id,
                error = %format!("{error:#}"),
                "expired artifact kept: deleting its metadata failed, so its bytes were put back"
            );
            return;
        }
    };

    // Retirement is what makes the artifact deleted. Counting it before the
    // tombstone is gone would report a cleanup that freed no space.
    if let Err(error) = staging.retire(state).await {
        summary.failures += 1;
        tracing::error!(
            artifact_id = artifact.id,
            error = %format!("{error:#}"),
            "expired artifact metadata is deleted, but its staged bytes remain"
        );
        return;
    }
    if deleted {
        summary.artifacts_deleted += 1;
    }
}

async fn delete_expired_cache(
    state: &AppState,
    cache: &ci_cache_entry::Model,
    summary: &mut CleanupResponse,
) {
    // The cache half deletes on the same reversible terms as the artifact
    // half above: archive out of the live namespace first, row second,
    // tombstone last. Nothing here may be fatal to the sweep either — one
    // cache entry that cannot be cleaned is a `failures` line, not a reason
    // to abandon every entry behind it and drop the summary on the floor.
    let staging = match CacheDeletionStaging::prepare(state, cache).await {
        Ok(staging) => staging,
        Err(error) => {
            summary.failures += 1;
            tracing::error!(cache_id = cache.id, error = %format!("{error:#}"), "refused to clean expired cache");
            return;
        }
    };

    let answer =
        rg_db::ops::ci_retention_ops::delete_cache_entry_if_expired(&state.db, cache).await;
    let deleted = match row_deletion::<ci_cache_entry::Entity>(&state.db, cache.id, answer).await {
        RowDeletion::Deleted(deleted) => deleted,
        RowDeletion::Undecided(_) => {
            summary.failures += 1;
            return;
        }
        RowDeletion::Refused(error) => {
            staging.restore(state).await;
            summary.failures += 1;
            tracing::error!(
                cache_id = cache.id,
                error = %format!("{error:#}"),
                "expired cache kept: deleting its entry failed, so its archive was put back"
            );
            return;
        }
    };

    if !deleted {
        // The row changed after `list_expired_cache`. If it still names the
        // staged publication, a reader merely refreshed its lifetime and
        // the archive must go back. If it points elsewhere (or the row is
        // already gone), the staged bytes are genuinely superseded and can
        // be retired without touching the live publication.
        let current = match rg_db::ops::ci_retention_ops::find_cache_entry(
            &state.db,
            cache.repo_id,
            &cache.key_hash,
        )
        .await
        {
            Ok(current) => current,
            Err(error) => {
                staging.restore(state).await;
                summary.failures += 1;
                tracing::error!(
                    cache_id = cache.id,
                    error = %format!("{error:#}"),
                    "expired cache changed during cleanup and ownership could not be re-read; its archive was put back"
                );
                return;
            }
        };
        if current.is_some_and(|entry| entry.id == cache.id && entry.file_path == cache.file_path) {
            staging.restore(state).await;
            return;
        }
        if let Err(error) = staging.retire(state).await {
            summary.failures += 1;
            tracing::error!(
                cache_id = cache.id,
                error = %format!("{error:#}"),
                "superseded expired cache entry is gone, but its staged archive remains"
            );
        }
        return;
    }

    // Retirement is what frees the space. Counting the entry before the
    // tombstone is gone would report a cleanup that reclaimed nothing.
    if let Err(error) = staging.retire(state).await {
        summary.failures += 1;
        tracing::error!(
            cache_id = cache.id,
            error = %format!("{error:#}"),
            "expired cache entry is deleted, but its staged archive remains"
        );
        return;
    }
    summary.caches_deleted += 1;
}

/// Reclaim only mature, unreferenced bytes. A manifest row is authoritative:
/// malformed historical JSON conservatively stops collection for this repo.
/// Keep the repository of `oci_repo` where it is, and answer its registry as it is
/// now: images are stored under the name of the repository, and the row in hand
/// can be from before a rename.
///
/// Nothing while the repository is being moved, deleted or imported into, or when
/// it is gone. The next pass comes back to it.
async fn keep_registry_in_place(
    state: &AppState,
    oci_repo: &oci_repository::Model,
    summary: &mut CleanupResponse,
) -> Option<(OperationLock, oci_repository::Model)> {
    let kept = async {
        let subject = Subject::Repository(oci_repo.repo_id);
        let Some(lock) = operation_lock::share_if_free(&state.repo_root, subject).await? else {
            return anyhow::Ok(None);
        };
        // The process that held the lock before may have died with the commit of
        // a rename under way: wait for the address it leaves.
        let repository = rg_db::read_decided::<Repository>(&state.db, oci_repo.repo_id).await?;
        if repository.is_none_or(|repository| repository.deleted_at.is_some()) {
            return Ok(None);
        }
        let current = rg_db::ops::oci_ops::find_repo_row_by_id(&state.db, oci_repo.id).await?;
        Ok(current.map(|current| (lock, current)))
    }
    .await;
    kept.unwrap_or_else(|error| {
        summary.failures += 1;
        tracing::error!(
            repo_id = oci_repo.repo_id,
            error = %format!("{error:#}"),
            "the images of a repository were not cleaned up: it cannot be told whether it is \
             being moved"
        );
        None
    })
}

/// What the images of a registry use, as far as its manifests have been read.
#[derive(Default)]
struct ImagesInUse {
    /// The last manifest read. Later ones have a higher id.
    cursor: i64,
    layers: HashSet<String>,
    manifests: HashSet<String>,
}

impl ImagesInUse {
    /// Read the manifests that have come since the last time. One that is gone
    /// since keeps what it used until the next pass.
    async fn read_on(
        &mut self,
        state: &AppState,
        oci_repo_id: i64,
        (owner, repo): (&str, &str),
    ) -> anyhow::Result<()> {
        use rg_core::package_registry::oci::ParsedManifest;
        loop {
            let page =
                rg_db::ops::oci_ops::list_manifest_page(&state.db, oci_repo_id, self.cursor, 10)
                    .await?;
            if page.is_empty() {
                return Ok(());
            }
            for manifest in page {
                let parsed = ParsedManifest::parse(manifest.manifest_json.as_bytes())?;
                self.layers.extend(parsed.referenced_blobs());
                self.manifests
                    .insert(state.oci_storage.manifest_storage_key(
                        owner,
                        repo,
                        &manifest.digest,
                    )?);
                self.cursor = manifest.id;
            }
        }
    }
}

/// The turns a collection takes at the metadata of a registry. While it has one no
/// manifest is published or retired, so what is in use is what `in_use` says.
struct CollectionTurns<'a> {
    state: &'a AppState,
    oci_repo_id: i64,
    address: (&'a str, &'a str),
    in_use: ImagesInUse,
    current: Option<(PublicationLease, Instant)>,
}

impl CollectionTurns<'_> {
    /// How long one turn goes on, up to the end of the deletion it is at.
    const LASTS: Duration = Duration::from_secs(1);
    /// Between two turns: longer than whoever waits for the lease lets pass before
    /// asking again, so that a push gets it whatever the size of the registry.
    const APART: Duration = Duration::from_millis(600);

    /// The lease to delete the next object under, and what is in use while it is
    /// held.
    async fn next(&mut self) -> anyhow::Result<(&PublicationLease, &ImagesInUse)> {
        let over = |(_, since): &(PublicationLease, Instant)| since.elapsed() >= Self::LASTS;
        if self.current.as_ref().is_some_and(over) {
            self.end().await;
            tokio::time::sleep(Self::APART).await;
        }
        if self.current.is_none() {
            let db = &self.state.db;
            let key = format!("oci/metadata/{}", self.oci_repo_id);
            let lease = rg_core::package_registry::oci::acquire_publication_lease(db, &key).await?;
            let exclusive = lease.exclusive();
            self.current = Some((lease, Instant::now()));
            // The previous holder might still be writing after lease expiry.
            anyhow::ensure!(
                exclusive,
                "OCI metadata lease was taken over; collection deferred"
            );
            let (lease, _) = self.current.as_ref().expect("begun above");
            let read = self
                .in_use
                .read_on(self.state, self.oci_repo_id, self.address);
            lease.scope(read).await?;
        }
        let (lease, _) = self
            .current
            .as_ref()
            .expect("begun above, if there was none");
        Ok((lease, &self.in_use))
    }

    async fn end(&mut self) {
        if let Some((lease, _)) = self.current.take() {
            let db = &self.state.db;
            rg_core::package_registry::oci::release_publication_lease(db, &lease).await;
        }
    }
}

/// Delete the layers no image of a registry uses, and the objects no row names.
///
/// That can take long, so it is done in turns ([`CollectionTurns`]) with room for
/// a push between them. At the beginning of each one what is in use is brought up
/// to date, and the lease is asked for again before every deletion: nothing goes
/// once somebody else could have pushed an image in between.
///
/// Each deletion has the objects of the repository to itself
/// ([`Subject::Objects`]): whoever publishes the same content would find it in
/// place, and the lease on its key can run out while it is being deleted. One that
/// meets a push is left for the next pass.
async fn cleanup_oci_repository(
    state: &AppState,
    oci_repo: &oci_repository::Model,
    owner: &str,
    repo: &str,
) -> anyhow::Result<(u64, u64)> {
    let mut turns = CollectionTurns {
        state,
        oci_repo_id: oci_repo.id,
        address: (owner, repo),
        in_use: ImagesInUse::default(),
        current: None,
    };
    // Not in a turn: there can be many, and pushes need not wait for them. The
    // first turn reads what came meanwhile.
    turns
        .in_use
        .read_on(state, oci_repo.id, (owner, repo))
        .await?;
    let collected = collect_in_turns(&mut turns, oci_repo).await;
    turns.end().await;
    collected
}

async fn collect_in_turns(
    turns: &mut CollectionTurns<'_>,
    oci_repo: &oci_repository::Model,
) -> anyhow::Result<(u64, u64)> {
    use rg_core::package_registry::oci::{
        acquire_publication_lease, release_publication_lease, renew_publication_lease,
    };
    /// Between two deletions. Whoever waits for the lock asks for it now and then,
    /// and would lose to a collection that takes it again at once.
    const PAUSE: Duration = operation_lock::ASKS_EVERY.saturating_mul(2);

    let state = turns.state;
    let (owner, repo) = turns.address;
    let oci_repo_id = oci_repo.id;
    let alone =
        || operation_lock::take_if_free(&state.repo_root, Subject::Objects(oci_repo.repo_id));
    let before = chrono::Utc::now() - chrono::Duration::hours(24);
    let mut removed_blobs = 0;
    for candidate in rg_db::ops::oci_ops::list_mature_blobs(&state.db, oci_repo_id, before).await? {
        if turns.in_use.layers.contains(&candidate.digest) {
            continue;
        }
        let (metadata, in_use) = turns.next().await?;
        // Asked again: the turn can have found a new image that uses it.
        if in_use.layers.contains(&candidate.digest) {
            continue;
        }
        let lease = acquire_publication_lease(&state.db, &candidate.storage_path).await?;
        let result = metadata
            .scope(lease.scope(async {
                if !lease.exclusive() {
                    return Ok(false);
                }
                let Some(objects) = alone().await? else {
                    return Ok(false);
                };
                let current =
                    rg_db::ops::oci_ops::find_blob(&state.db, oci_repo_id, &candidate.digest)
                        .await?;
                if current
                    .as_ref()
                    .is_none_or(|row| row.id != candidate.id || row.created_at >= before)
                {
                    return Ok(false);
                }
                renew_publication_lease(&state.db, metadata).await?;
                if !rg_db::ops::oci_ops::delete_mature_blob(&state.db, candidate.id, before).await?
                {
                    return Ok(false);
                }
                let deletion = state
                    .oci_storage
                    .discard_published_object(&candidate.storage_path);
                objects.scope(deletion).await?;
                Ok::<_, anyhow::Error>(true)
            }))
            .await;
        release_publication_lease(&state.db, &lease).await;
        if result? {
            removed_blobs += 1;
            tokio::time::sleep(PAUSE).await;
        }
    }

    // A crash between metadata deletion and byte deletion can leave an object
    // with no row. Sweep only old objects and re-check under their key lease.
    // Every row counts, however new: another server's clock can be ahead.
    let recorded: HashSet<_> = rg_db::ops::oci_ops::list_blobs(&state.db, oci_repo_id)
        .await?
        .into_iter()
        .map(|blob| blob.storage_path)
        .collect();
    let mut removed_orphans = 0;
    for object in state
        .oci_storage
        .list_published_objects(owner, repo)
        .await?
    {
        let key = object.key.as_str();
        if recorded.contains(key)
            || turns.in_use.manifests.contains(key)
            || object.modified.is_none_or(|time| {
                SystemTime::now().duration_since(time).unwrap_or_default()
                    < Duration::from_secs(24 * 60 * 60)
            })
        {
            continue;
        }
        let (metadata, in_use) = turns.next().await?;
        if in_use.manifests.contains(key) {
            continue;
        }
        let lease = acquire_publication_lease(&state.db, key).await?;
        let result = metadata
            .scope(lease.scope(async {
                if !lease.exclusive() {
                    return Ok(false);
                }
                let Some(objects) = alone().await? else {
                    return Ok(false);
                };
                // A blob finalizer can publish while the repository lease is held,
                // but its key lease forces it to finish before this recheck.
                let current_blobs = rg_db::ops::oci_ops::list_blobs(&state.db, oci_repo_id).await?;
                if current_blobs.iter().any(|blob| blob.storage_path == key) {
                    return Ok(false);
                }
                renew_publication_lease(&state.db, metadata).await?;
                let deletion = state.oci_storage.discard_published_object(key);
                if objects.scope(deletion).await.is_err() {
                    return Err(anyhow::anyhow!("could not remove orphan OCI object {key}"));
                }
                Ok::<_, anyhow::Error>(true)
            }))
            .await;
        release_publication_lease(&state.db, &lease).await;
        if result? {
            removed_orphans += 1;
            tokio::time::sleep(PAUSE).await;
        }
    }
    Ok((removed_blobs, removed_orphans))
}

async fn artifact_repo_id(state: &AppState, job_id: i64) -> anyhow::Result<Option<i64>> {
    let Some(job) = rg_db::ops::pipeline_ops::get_job_without_log(&state.db, job_id).await? else {
        return Ok(None);
    };
    let Some(stage) = rg_db::ops::pipeline_ops::get_stage_by_id(&state.db, job.stage_id).await?
    else {
        return Ok(None);
    };
    Ok(
        rg_db::ops::pipeline_ops::get_pipeline(&state.db, stage.pipeline_id)
            .await?
            .map(|pipeline| pipeline.repo_id),
    )
}

/// One actionable line for a filesystem failure on a CI cache archive.
///
/// The cleanup loop only logs `cache_id`, so a bare `io::Error` from the unlink
/// path leaves an operator with an errno against a `_ci_cache/<repo_id>/` file
/// that is never named — the same anonymous failure the write half of these
/// endpoints already spells out via `cache_path_error`.
fn cache_cleanup_error(what: &str, path: &FsPath, error: &std::io::Error) -> anyhow::Error {
    rg_core::platform::fs::path_error(what, path, error, rg_core::platform::fs::CI_CACHE_DIR_HINT)
}

/// An expired cache archive, renamed beside itself.
#[derive(Debug)]
struct StagedCacheArchive {
    live: PathBuf,
    staged: PathBuf,
}

/// An expired CI cache archive, taken out of the live namespace but not yet
/// destroyed.
///
/// Unlinking the archive first and deleting its row second is not compensable:
/// a metadata failure after a successful unlink leaves a live entry naming an
/// archive this sweep already destroyed, and every `download_cache` on that key
/// fails until the next pass — an hour later — comes back for the row. Cache is
/// recoverable data, so the damage is a stall rather than a loss, but the
/// reversible order costs one rename and removes the window entirely, which is
/// what the artifact half of this same sweep already does.
#[derive(Debug)]
struct CacheDeletionStaging {
    cache_id: i64,
    archive: Option<StagedCacheArchive>,
    /// The id this deletion's journal entry is filed under, once one has been
    /// opened. `None` is the staging that moved nothing — an archive an
    /// operator already removed by hand.
    deletion_id: Option<String>,
}

impl CacheDeletionStaging {
    /// Move the archive out of the live namespace.
    ///
    /// The archive is found the way every reader finds it, by the recorded file
    /// name inside the repository's cache directory under the current
    /// `repo_root` (`rg_core::ci_cache::recorded_archive`). Taking the recorded
    /// path literally used to disagree with them: after the data directory
    /// moved, the old spelling named nothing, the entry was deleted as if its
    /// archive were already gone, and the archive stayed on disk with no row.
    ///
    /// An archive that is already gone is the end state this call is asked for,
    /// so it stages nothing and succeeds — otherwise an entry whose file an
    /// operator removed by hand could never be cleaned at all. A path that
    /// resolves outside the repository's cache directory (through a symlink),
    /// or a filesystem failure, fails here — before the entry is touched.
    async fn prepare(
        state: &AppState,
        cache: &rg_db::entities::ci_cache_entry::Model,
    ) -> anyhow::Result<Self> {
        let mut staging = Self {
            cache_id: cache.id,
            archive: None,
            deletion_id: None,
        };
        let root = rg_core::ci_cache::archive_dir(&state.repo_root, cache.repo_id);
        let Some(live) =
            rg_core::ci_cache::recorded_archive(&state.repo_root, cache.repo_id, &cache.file_path)
        else {
            anyhow::bail!(
                "stored path {} does not name a CI cache archive",
                cache.file_path
            );
        };
        let row = rg_core::deletion_recovery::DeletedRow::CacheArchive {
            repo_id: cache.repo_id,
            path: cache.file_path.clone(),
        };
        // An earlier sweep that could not put the archive back is why it may look
        // gone.
        rg_core::deletion_recovery::settle_row_deletions(
            state.blob_storage.as_ref(),
            &state.db,
            &row,
        )
        .await?;
        if !live.exists() {
            return Ok(staging);
        }
        let canonical_path = tokio::fs::canonicalize(&live)
            .await
            .map_err(|error| cache_cleanup_error("CI cache archive", &live, &error))?;
        let canonical_root = tokio::fs::canonicalize(&root)
            .await
            .map_err(|error| cache_cleanup_error("CI cache directory", &root, &error))?;
        if !canonical_path.starts_with(&canonical_root) {
            anyhow::bail!(
                "stored path {} is outside managed storage root {}",
                canonical_path.display(),
                canonical_root.display()
            );
        }
        let deletion_id = uuid::Uuid::new_v4().simple().to_string();
        let staged = match canonical_path.file_name() {
            Some(name) => canonical_path
                .with_file_name(format!("{}.deleted-{deletion_id}", name.to_string_lossy())),
            None => anyhow::bail!(
                "stored path {} does not name a CI cache archive",
                canonical_path.display()
            ),
        };
        // Declared before the rename: a stop between the two leaves a live entry
        // whose archive is one name away, and this entry is what a later
        // startup pass reads to put it back. See `rg_core::deletion_recovery`.
        rg_core::deletion_recovery::open_row_deletion(
            state.blob_storage.as_ref(),
            &state.db,
            &deletion_id,
            "CI cache archive",
            None,
            row,
            vec![rg_core::deletion_recovery::StagedBytes::path(
                &canonical_path,
                &staged,
            )?],
        )
        .await?;
        staging.deletion_id = Some(deletion_id.clone());

        match rg_core::operation_lock::rename(&canonical_path, &staged).await {
            Ok(()) => {
                staging.archive = Some(StagedCacheArchive {
                    live: canonical_path,
                    staged,
                })
            }
            // Removed between the check and the rename: nothing left to stage.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(
                    cache_cleanup_error("CI cache archive", &canonical_path, &error).context(
                        format!(
                            "failed to stage expired CI cache archive at {}",
                            staged.display()
                        ),
                    ),
                );
            }
        }
        Ok(staging)
    }

    /// Put the archive back where the surviving entry expects it.
    ///
    /// Compensation on an error path: the sweep still has to report the original
    /// failure, so a failed restore can only be logged. When it fails the entry
    /// is live again while its archive sits under a name only the journal
    /// records, so that stays, for recovery or the next sweep to settle.
    async fn restore(&self, state: &AppState) {
        let mut complete = true;
        if let Some(archive) = &self.archive {
            if let Err(error) =
                rg_core::operation_lock::rename(&archive.staged, &archive.live).await
            {
                tracing::warn!(
                    cache_id = self.cache_id,
                    staged_at = %archive.staged.display(),
                    belongs_at = %archive.live.display(),
                    %error,
                    "failed to restore an expired CI cache archive after cleanup aborted — the surviving entry points at missing bytes until recovery puts the file back"
                );
                complete = matches!(tokio::fs::try_exists(&archive.staged).await, Ok(false));
            }
        }
        if let Some(deletion_id) = self.deletion_id.as_ref().filter(|_| complete) {
            rg_core::deletion_recovery::close(state.blob_storage.as_ref(), deletion_id).await;
        }
    }

    /// Destroy the tombstone, once the entry is gone.
    ///
    /// After the entry commits there is nothing to roll back — the live name is
    /// already free — so a failure here is cleanup debt, not a lost deletion. It
    /// is still returned: counting a cache whose bytes are still parked would
    /// report space this pass never reclaimed.
    async fn retire(self, state: &AppState) -> anyhow::Result<()> {
        // Before the unlink, and before the early return: the marker is what
        // stops a startup pass restoring bytes whose entry is already gone, and
        // the journal has to be closed even when there was nothing to remove.
        // A failure to mark is reported rather than allowed to stop the
        // retirement — see `StagedPackageVersion::retire`.
        let mut cleanup_error = None;
        if let Some(deletion_id) = &self.deletion_id {
            if let Err(error) =
                rg_core::deletion_recovery::mark_committed(state.blob_storage.as_ref(), deletion_id)
                    .await
            {
                tracing::warn!(
                    cache_id = self.cache_id,
                    error = %format!("{error:#}"),
                    "CI cache entry is deleted, but the deletion could not be marked committed"
                );
                cleanup_error = Some(error);
            }
        }

        let removed = self.retire_archive().await;
        // Closed only once the tombstone is actually gone. A staged archive
        // that would not unlink used to be an operator's job forever; with the
        // marker already down, keeping the entry hands it to the next startup
        // pass instead, which destroys it and closes the entry then.
        if removed.is_ok() {
            if let Some(deletion_id) = &self.deletion_id {
                rg_core::deletion_recovery::close(state.blob_storage.as_ref(), deletion_id).await;
            }
        }
        match (removed, cleanup_error) {
            (Err(error), _) => Err(error),
            (Ok(()), Some(error)) => Err(error),
            (Ok(()), None) => Ok(()),
        }
    }

    async fn retire_archive(&self) -> anyhow::Result<()> {
        let Some(archive) = &self.archive else {
            return Ok(());
        };
        match rg_core::operation_lock::remove_file(&archive.staged).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                tracing::warn!(
                    cache_id = self.cache_id,
                    staged_at = %archive.staged.display(),
                    %error,
                    "CI cache entry is deleted, but its staged archive remains until recovery removes it"
                );
                Err(
                    cache_cleanup_error("staged CI cache archive", &archive.staged, &error)
                        .context("failed to retire a deleted CI cache archive"),
                )
            }
        }
    }
}

/// One info line per pass that changed anything, carrying every counter.
///
/// The counters are destructured rather than read by name, so a new one cannot
/// be left out of the line or out of the "did anything happen" test. The OCI
/// blob collector shipped that way: it deleted blobs hourly and the line only
/// appeared when CI artifacts happened to expire in the same pass
/// (card_84a0006d0520).
fn log_cleanup_summary(summary: &CleanupResponse) {
    let &CleanupResponse {
        artifacts_deleted,
        caches_deleted,
        logs_deleted,
        oci_uploads_deleted,
        oci_blobs_deleted,
        oci_orphan_objects_deleted,
        failures,
    } = summary;
    let changed = [
        artifacts_deleted,
        caches_deleted,
        logs_deleted,
        oci_uploads_deleted,
        oci_blobs_deleted,
        oci_orphan_objects_deleted,
        failures,
    ]
    .iter()
    .any(|count| *count > 0);
    if changed {
        tracing::info!(
            artifacts = artifacts_deleted,
            caches = caches_deleted,
            logs = logs_deleted,
            oci_uploads = oci_uploads_deleted,
            oci_blobs = oci_blobs_deleted,
            oci_orphan_objects = oci_orphan_objects_deleted,
            failures,
            "CI retention cleanup completed"
        )
    }
}

pub async fn run_cleanup_loop(
    state: AppState,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let mut summary = CleanupResponse::default();
        let result = clean_up(&state, None, &mut summary).await;
        log_cleanup_summary(&summary);
        if let Err(error) = result {
            tracing::error!(error = %format!("{error:#}"), "CI retention cleanup failed");
        }
        if *shutdown_rx.borrow() {
            tracing::info!("CI retention cleanup received shutdown, stopping");
            break;
        }
        let most = state.storage_limits.ci_tool_caches_max_bytes;
        match rg_core::ci::tool_caches::sweep(&state.db, &state.repo_root, most).await {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "deleted unused CI tool caches"),
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "CI tool cache cleanup failed")
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(3600)) => {}
            _ = shutdown_rx.changed() => {
                tracing::info!("CI retention cleanup received shutdown, stopping");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{log_cleanup_summary, CleanupResponse};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log lock").extend_from_slice(buf);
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

    fn logged(summary: &CleanupResponse) -> String {
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || log_cleanup_summary(summary));
        let bytes = logs.0.lock().expect("log lock").clone();
        String::from_utf8(bytes).expect("logs are UTF-8")
    }

    #[test]
    fn a_pass_that_only_collected_oci_blobs_is_logged_with_both_counters() {
        let line = logged(&CleanupResponse {
            oci_blobs_deleted: 3,
            oci_orphan_objects_deleted: 2,
            ..CleanupResponse::default()
        });
        assert!(line.contains("CI retention cleanup completed"), "{line}");
        assert!(line.contains("oci_blobs=3"), "{line}");
        assert!(line.contains("oci_orphan_objects=2"), "{line}");

        let orphans_only = logged(&CleanupResponse {
            oci_orphan_objects_deleted: 1,
            ..CleanupResponse::default()
        });
        assert!(
            orphans_only.contains("oci_orphan_objects=1"),
            "{orphans_only}"
        );

        let logs_only = logged(&CleanupResponse {
            logs_deleted: 4,
            ..CleanupResponse::default()
        });
        assert!(logs_only.contains("logs=4"), "{logs_only}");
    }

    #[test]
    fn an_idle_pass_stays_silent() {
        assert_eq!(logged(&CleanupResponse::default()), "");
    }
}
