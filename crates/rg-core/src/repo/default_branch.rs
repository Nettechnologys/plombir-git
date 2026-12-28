//! The default branch of a repository is written twice, `HEAD` first and its row
//! second, and nothing makes the two one. A server that was killed in between
//! leaves a repository whose clone checks out one branch and whose page shows
//! another, or, after a first push, answers that it has none.
//!
//! What is right then, and the locks it is found out under, is
//! [`service::settle_head`]'s to say. Here is who looks for such a repository.
//!
//! A server killed before the first of the two, right after a first push, leaves
//! them agreed on a branch nobody made. That push had one to [`choose`] all the
//! same, and it is chosen now.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rg_db::entities::{mirror, repository};
use rg_db::ops::{mirror_ops, org_ops, repo_ops, user_ops};
use sea_orm::DatabaseConnection;

use super::service;
use crate::operation_lock;

/// The default branch of a repository in which `named`, the one it was to have,
/// may not have been made: which of `branches` that is.
pub(crate) fn choose(branches: &[&str], named: &str) -> Option<String> {
    [named, "main", "master"]
        .into_iter()
        .find(|wanted| branches.contains(wanted))
        .or_else(|| branches.first().copied())
        .map(str::to_string)
}

/// Repositories read from the database at a time.
const PAGE: u64 = 200;

/// Make `HEAD` and the row of every repository name one default branch, where a
/// change of it was cut short. When the server starts, and once a day for what
/// another server of the same database left.
///
/// Of a repository that is in order it reads `HEAD` and looks for one branch, and
/// takes no lock for it. One that is being moved, deleted or imported into is left for the next
/// pass.
pub async fn settle_default_branches(db: &DatabaseConnection, repo_root: &Path) {
    let mut after = 0;
    loop {
        let page = match page_after(db, repo_root, after).await {
            Ok(page) => page,
            Err(error) => {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "could not look for repositories whose HEAD is not at their default branch; \
                     the next daily pass tries again"
                );
                return;
            }
        };
        let Some(last) = page.last else {
            return;
        };
        after = last;
        for repo_id in page.apart {
            match settle(db, repo_root, repo_id).await {
                Ok(()) => {}
                Err(error)
                    if operation_lock::is_busy(&error) || error.is::<crate::error::NotFound>() => {}
                Err(error) => tracing::warn!(
                    repo_id,
                    error = %format!("{error:#}"),
                    "not known which default branch a repository has; the next daily pass asks \
                     again"
                ),
            }
        }
    }
}

async fn settle(db: &DatabaseConnection, repo_root: &Path, repo_id: i64) -> Result<()> {
    service::settle_head_in_place(db, repo_root, repo_id).await?;
    // What a mirror has is its upstream's to say, and each pass of it asks.
    let mirror = mirror_ops::find_by_repo_id(db, repo_id).await?;
    if mirror.is_some_and(|mirror| mirror.status != mirror::STATUS_INACTIVE) {
        return Ok(());
    }
    let Some(repository) = repo_ops::find_by_id(db, repo_id).await? else {
        return Ok(());
    };
    let chosen = service::adopt_unborn_default_branch(db, repo_root, repo_id, move |repo_path| {
        let found = rg_git::ref_advertisement::collect(repo_path)?;
        if found.head_oid.is_some() {
            return Ok(None);
        }
        let branches: Vec<&str> = found
            .refs
            .iter()
            .filter_map(|(_, name)| name.strip_prefix("refs/heads/"))
            .collect();
        Ok(choose(&branches, &repository.default_branch))
    })
    .await?;
    if let Some(branch) = chosen {
        tracing::info!(
            repo_id,
            branch,
            "chose a default branch among those of a repository that had none"
        );
    }
    Ok(())
}

struct Page {
    /// The highest id in it, unless it is empty.
    last: Option<i64>,
    /// Those whose `HEAD` is somewhere else than their row says, or at a branch
    /// that does not exist while others do.
    apart: Vec<i64>,
}

async fn page_after(db: &DatabaseConnection, repo_root: &Path, after: i64) -> Result<Page> {
    let repositories = repo_ops::list_live_after(db, after, PAGE).await?;
    let last = repositories.last().map(|repository| repository.id);
    let looked_at = with_paths(db, repo_root, repositories).await?;
    let apart = tokio::task::spawn_blocking(move || {
        looked_at
            .into_iter()
            .filter(|(repository, path)| {
                let branch = &repository.default_branch;
                !head_is_at(path, branch) || (!has_branch(path, branch) && has_branches(path))
            })
            .map(|(repository, _)| repository.id)
            .collect()
    })
    .await?;
    Ok(Page { last, apart })
}

/// Whether the `HEAD` file of the repository at `path` names `branch`. One that is
/// not there is no news either: the repository is being created or moved.
fn head_is_at(path: &Path, branch: &str) -> bool {
    match std::fs::read_to_string(path.join("HEAD")) {
        Ok(head) => head.trim_end() == format!("ref: refs/heads/{branch}"),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Whether the repository at `path` seems to have `branch`. One that cannot be read
/// is looked at under its lock.
fn has_branch(path: &Path, branch: &str) -> bool {
    path.join("refs/heads").join(branch).is_file()
        || packed_refs(path)
            .lines()
            .filter_map(|line| line.split_once(" refs/heads/"))
            .any(|(_, packed)| packed == branch)
}

/// Whether the repository at `path` seems to have any branch.
fn has_branches(path: &Path) -> bool {
    std::fs::read_dir(path.join("refs/heads")).is_ok_and(|mut entries| entries.next().is_some())
        || packed_refs(path).contains(" refs/heads/")
}

fn packed_refs(path: &Path) -> String {
    std::fs::read_to_string(path.join("packed-refs")).unwrap_or_default()
}

/// Where each of `repositories` is, without a question to the database for each.
async fn with_paths(
    db: &DatabaseConnection,
    repo_root: &Path,
    repositories: Vec<repository::Model>,
) -> Result<Vec<(repository::Model, PathBuf)>> {
    let organizations: Vec<i64> = repositories.iter().filter_map(|repo| repo.org_id).collect();
    let owners: Vec<i64> = repositories
        .iter()
        .filter(|repo| repo.org_id.is_none())
        .map(|repo| repo.owner_id)
        .collect();
    let organizations: HashMap<i64, String> = org_ops::get_orgs_by_ids(db, &organizations)
        .await?
        .into_iter()
        .map(|organization| (organization.id, organization.name))
        .collect();
    let owners: HashMap<i64, String> = user_ops::find_by_ids(db, &owners)
        .await?
        .into_iter()
        .map(|owner| (owner.id, owner.username))
        .collect();
    Ok(repositories
        .into_iter()
        .filter_map(|repository| {
            let namespace = match repository.org_id {
                Some(organization) => organizations.get(&organization)?,
                None => owners.get(&repository.owner_id)?,
            };
            let path = repo_root.join(format!("{namespace}/{}.git", repository.name));
            Some((repository, path))
        })
        .collect())
}
