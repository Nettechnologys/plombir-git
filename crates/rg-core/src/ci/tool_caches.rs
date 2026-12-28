//! `RUNNER_TOOL_CACHE` of the jobs of this server: which of them keep one, where
//! the embedded runner has it, and when it goes.
//!
//! As with [`crate::ci_cache::CacheScope`], what a job leaves is for the jobs of
//! its own ref, and a new ref has the use of what the default branch keeps. The
//! files are run rather than unpacked, and a job may change them at any time, so
//! it gets a copy of its own ([`rg_process::tool_cache`]).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use rg_db::entities::pipeline;
use rg_db::DatabaseConnection;
use rg_process::tool_cache::{self, ToolCache};

/// The directory under the storage root that holds those of the embedded runner,
/// by repository id.
const DIRECTORY: &str = "_ci_tool_caches";

/// Where an earlier version had one for each repository. Its jobs wrote to that
/// directory itself, so nothing in there is gone by.
const SHARED_DIRECTORY: &str = "_ci_tool_cache";

/// Whose tool cache a job uses.
pub struct ToolCacheRefs {
    /// The ref the job is for.
    pub own: String,
    /// The default branch, whose tools a new cache begins with.
    pub default: String,
}

/// Whose tool cache the jobs of `pipeline` use; `None` when they get an empty one
/// each, which goes with the job.
///
/// A branch has one, and so has a pull request from a branch of this repository.
/// One whose head comes from elsewhere has none, and neither has what is built
/// once, a tag or a merge group.
pub async fn refs_of_pipeline(
    db: &DatabaseConnection,
    pipeline: &pipeline::Model,
) -> Result<Option<ToolCacheRefs>> {
    let Some(own) = ref_of_pipeline(db, pipeline).await? else {
        return Ok(None);
    };
    let repository = rg_db::ops::repo_ops::find_by_id(db, pipeline.repo_id)
        .await?
        .with_context(|| {
            format!(
                "repository {} not found for its tool cache",
                pipeline.repo_id
            )
        })?;
    let default = tool_cache::qualified_ref(&repository.default_branch);
    Ok(Some(ToolCacheRefs { own, default }))
}

async fn ref_of_pipeline(
    db: &DatabaseConnection,
    pipeline: &pipeline::Model,
) -> Result<Option<String>> {
    let reference = tool_cache::qualified_ref(&pipeline.ref_name);
    if reference.starts_with("refs/heads/") {
        return Ok(Some(reference));
    }
    let Some(number) = crate::pull_request::ci::pull_request_number_of_ref(&reference) else {
        return Ok(None);
    };
    let pr = rg_db::ops::pull_request_ops::find_by_repo_and_number(db, pipeline.repo_id, number)
        .await
        .context("load the pull request a pipeline is for")?;
    let own = pr.is_some_and(|pr| pr.head_repo_id.is_none() && !pr.head_is_external);
    Ok(own.then_some(reference))
}

/// The tool cache of the ref of `pipeline_id` in this server's own storage, for
/// a job that is about to run. Others go when all take more than `most` bytes, and
/// the job does not wait until they are deleted.
pub async fn of_pipeline(
    db: &DatabaseConnection,
    storage_root: &Path,
    pipeline_id: i64,
    most: Option<u64>,
) -> Result<Option<ToolCache>> {
    let pipeline = rg_db::ops::pipeline_ops::get_pipeline(db, pipeline_id)
        .await?
        .with_context(|| format!("pipeline {pipeline_id} not found for its tool cache"))?;
    let Some(refs) = refs_of_pipeline(db, &pipeline).await? else {
        return Ok(None);
    };
    let root = storage_root
        .join(DIRECTORY)
        .join(pipeline.repo_id.to_string());
    let cache = tokio::task::spawn_blocking(move || {
        ToolCache::of(&root, "", &refs.own, Some(&refs.default))
    })
    .await?
    .context("make the tool cache of a ref")?;
    if let Some(most) = most {
        let made_room = async {
            let roots = roots_in(storage_root).await?;
            let make_room = move || rg_process::tool_cache_limit::make_room(&roots, most);
            anyhow::Ok(tokio::task::spawn_blocking(make_room).await?)
        };
        match made_room.await {
            Ok(roots) if roots.is_empty() => {}
            Ok(roots) => tool_cache::delete_in_background(roots),
            Err(error) => tracing::warn!(
                error = %format!("{error:#}"),
                "could not hold the tool caches to their limit; the next pass tries again"
            ),
        }
    }
    Ok(Some(cache))
}

/// The directories of all repositories.
async fn roots_in(storage_root: &Path) -> Result<Vec<PathBuf>> {
    let directory = storage_root.join(DIRECTORY);
    let repositories = repositories_in(&directory).await?;
    Ok(repositories
        .into_iter()
        .map(|repo_id| directory.join(repo_id.to_string()))
        .collect())
}

/// Delete the tool caches of deleted branches and repositories, and those no
/// job used for [`tool_cache::KEPT_FOR`], and as many of the others as `most`
/// bytes have no room for. How many went.
pub async fn sweep(
    db: &DatabaseConnection,
    storage_root: &Path,
    most: Option<u64>,
) -> Result<usize> {
    let mut repositories = repositories_in(&storage_root.join(DIRECTORY)).await?;
    repositories.extend(repositories_in(&storage_root.join(SHARED_DIRECTORY)).await?);
    let mut removed = 0;
    for repo_id in repositories {
        match sweep_repository(db, storage_root, repo_id).await {
            Ok(count) => removed += count,
            Err(error) => tracing::warn!(
                repo_id,
                error = %format!("{error:#}"),
                "failed to delete unused tool caches; the next pass tries again"
            ),
        }
    }
    if let Some(most) = most {
        let roots = roots_in(storage_root).await?;
        let keep = move || rg_process::tool_cache_limit::keep_within(&roots, most);
        removed += tokio::task::spawn_blocking(keep)
            .await?
            .context("hold the tool caches to their limit")?;
    }
    Ok(removed)
}

/// The repositories that have an entry in `directory`.
async fn repositories_in(directory: &Path) -> Result<BTreeSet<i64>> {
    let mut entries = match tokio::fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error).context("list the tool caches"),
    };
    let mut repositories = BTreeSet::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        repositories.extend(name.to_str().and_then(|name| name.parse::<i64>().ok()));
    }
    Ok(repositories)
}

async fn sweep_repository(
    db: &DatabaseConnection,
    storage_root: &Path,
    repo_id: i64,
) -> Result<usize> {
    let root = storage_root.join(DIRECTORY).join(repo_id.to_string());
    let shared = storage_root
        .join(SHARED_DIRECTORY)
        .join(repo_id.to_string());
    if rg_db::ops::repo_ops::find_by_id(db, repo_id)
        .await?
        .is_none()
    {
        return tokio::task::spawn_blocking(move || {
            rg_process::job_directory::remove(&shared)
                .context("delete the tool cache of an earlier version")?;
            Ok(tool_cache::sweep_all(&root)?)
        })
        .await?;
    }
    let (owner, name) = crate::repo::service::repository_identity(db, repo_id).await?;
    let repository = storage_root.join(owner).join(format!("{name}.git"));
    tokio::task::spawn_blocking(move || {
        let removed = tool_cache::sweep(&root, |reference| {
            reference.starts_with("refs/heads/")
                && match crate::repo::refs::ref_value(&repository, reference) {
                    Ok(value) => value.is_none(),
                    Err(error) => {
                        tracing::warn!(
                            repo_id,
                            error = %format!("{error:#}"),
                            "could not tell whether a branch still exists; its tool cache stays"
                        );
                        false
                    }
                }
        })?;
        let shared = tool_cache::sweep_shared(&shared, &root)?;
        Ok(removed + usize::from(shared))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch takes its tool cache with it; the one of a branch that is there
    /// stays, and a repository that is gone leaves none.
    #[tokio::test]
    async fn a_deleted_branch_takes_its_tool_cache_with_it() {
        use sea_orm::{ActiveModelTrait as _, Set};

        let temp = tempfile::tempdir().unwrap();
        let db = rg_db::connect_with_pool(
            &format!("sqlite://{}?mode=rwc", temp.path().join("t.db").display()),
            rg_db::TEST_CONNECT_TIMEOUT_SECS,
            rg_db::DEFAULT_IDLE_TIMEOUT_SECS,
            rg_db::DEFAULT_MAX_CONNECTIONS,
        )
        .await
        .unwrap();
        rg_db::run_migrations(&db).await.unwrap();
        let user = rg_db::ops::user_ops::create_user(&db, "ann", "ann@example.com", "x", "Ann")
            .await
            .unwrap();
        let now = chrono::Utc::now();
        let repo = rg_db::entities::repository::ActiveModel {
            owner_id: Set(user.id),
            name: Set("repo".into()),
            is_private: Set(false),
            default_branch: Set("main".into()),
            stars_count: Set(0),
            forks_count: Set(0),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap();
        let bare = temp.path().join("ann/repo.git");
        let git = |args: &[&str]| {
            let identity = [
                ("GIT_AUTHOR_NAME", "a"),
                ("GIT_AUTHOR_EMAIL", "a@example.com"),
                ("GIT_COMMITTER_NAME", "a"),
                ("GIT_COMMITTER_EMAIL", "a@example.com"),
            ];
            let gateway = rg_git::cli_gateway::global_gateway().as_ref().unwrap();
            let output = gateway.run_with_env(args, Some(&bare), &identity).unwrap();
            output.ensure_success().unwrap();
            output.stdout_str().trim().to_string()
        };
        std::fs::create_dir_all(&bare).unwrap();
        git(&["init", "--bare", "-q", "."]);
        let tree = git(&["hash-object", "-t", "tree", "-w", "/dev/null"]);
        let commit = git(&["commit-tree", &tree, "-m", "first"]);
        git(&["update-ref", "refs/heads/main", &commit]);

        let mut kept = Vec::new();
        for (repo_id, ref_name) in [
            (repo.id, "main"),
            (repo.id, "refs/heads/deleted"),
            (repo.id + 1, "refs/heads/main"),
        ] {
            let root = temp.path().join(DIRECTORY).join(repo_id.to_string());
            let reference = tool_cache::qualified_ref(ref_name);
            let cache = ToolCache::of(&root, "", &reference, None).unwrap();
            kept.push(cache.path().to_path_buf());
        }
        // What an earlier version kept, one directory for a repository.
        let shared = [repo.id, repo.id + 1].map(|repo_id| {
            let shared = temp.path().join("_ci_tool_cache").join(repo_id.to_string());
            std::fs::create_dir_all(shared.join("node/22.0.0")).unwrap();
            shared
        });
        sweep(&db, temp.path(), None).await.unwrap();
        let there: Vec<bool> = kept.iter().map(|path| path.is_dir()).collect();
        assert_eq!(there, [true, false, false]);
        assert_eq!(
            shared.map(|path| path.join("node/22.0.0").is_dir()),
            [true, false],
            "a server of the earlier version may still use the first"
        );
        let gone = temp.path().join(DIRECTORY).join((repo.id + 1).to_string());
        assert!(!gone.exists(), "nothing of a deleted repository is left");
    }
}
