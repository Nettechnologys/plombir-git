//! Branches of this repository that hold code nobody with write access has
//! accepted: written outside it (card_e0da85bcaa76), or by an agent run.
//!
//! An imported pull request that came from a fork has no fork here: its head is
//! a branch the import made in the imported repository itself. The code on it is
//! still what somebody without write access sent, workflow files included, and a
//! pipeline would hand it the repository's CI secrets. So its row says
//! `head_is_external`, and CI of its head waits for a person's approval of the
//! exact commit, as a fork's does. This module asks the same of everything else
//! that builds such code: a push to the branch, a run started by hand or by a
//! schedule, and a pipeline that exists already and is retried or let past a
//! manual or an environment gate. That one is known by the ref in its row,
//! which for a pull request and for a merge group is not a branch.
//!
//! An agent's branch is asked about in the same way. No push to it starts a
//! pipeline, but the approval of its pull request does
//! ([`crate::agent::branch_ci`]), and that pipeline names the branch.

use anyhow::Result;
use rg_db::entities::repository;
use rg_db::ops::{agent_run_ops, imported_object_ops, merge_queue_ops, pull_request_ops};
use sea_orm::DatabaseConnection;

use super::ci::{
    fork_head_ci_is_approved, holds_agent_writes, pull_request_number_of_ref,
    ref_under_agent_write_prefix,
};

/// What to tell somebody who asked for a pipeline that is held.
pub const HELD: &str = "this code comes from outside this repository or from an agent, and \
                        nobody with write access has approved this commit; approve CI for it on \
                        its pull request first";

/// Whether CI of `refname` at `commit_sha` waits for somebody to approve it.
pub async fn is_held(
    db: &DatabaseConnection,
    repository: &repository::Model,
    refname: &str,
    commit_sha: &str,
) -> Result<bool> {
    if let Some(number) = pull_request_number_of_ref(refname) {
        let pr = pull_request_ops::find_by_repo_and_number(db, repository.id, number).await?;
        return Ok(match pr {
            Some(pr) => !fork_head_ci_is_approved(db, repository, &pr, commit_sha).await?,
            // Whose code it is cannot be told.
            None => true,
        });
    }
    if let Some(entry_id) = refname.strip_prefix(super::merge_queue::GROUP_REF_PREFIX) {
        return group_is_held(db, repository, entry_id, commit_sha).await;
    }
    // Where the server keeps commits for itself, the heads of pull requests
    // among them. Nobody can approve one there; its pull request is the place.
    if rg_git::ref_advertisement::is_server_owned(refname) {
        return Ok(true);
    }
    let Some(branch) = refname.strip_prefix("refs/heads/") else {
        return Ok(false);
    };
    if imported_object_ops::is_claimed_branch(db, repository.id, branch).await? {
        // Its pull request is not written yet, or never was.
        return Ok(true);
    }
    let is_somebody_elses = pull_request_ops::has_external_with_head(db, repository.id, branch)
        .await?
        || ref_under_agent_write_prefix(db, repository.id, refname).await?
        // A run of a version that gave it no prefix.
        || agent_run_ops::has_pull_request_from(db, repository.id, branch).await?;
    if !is_somebody_elses {
        return Ok(false);
    }
    // Without a pull request there is nowhere to approve it.
    let stamped =
        pull_request_ops::list_ci_approved_with_head(db, repository.id, branch, commit_sha).await?;
    for pr in &stamped {
        // One that needs no approval has none to give either.
        let needs_approval = pr.head_is_external || holds_agent_writes(db, pr).await?;
        if needs_approval && fork_head_ci_is_approved(db, repository, pr, commit_sha).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a pipeline started by `event` for `refname` is that of a merge group:
/// the one kind that is built, and built again, from a ref of the server's own.
pub fn is_merge_group(event: &str, refname: &str) -> bool {
    event == "merge_group" && refname.starts_with(super::merge_queue::GROUP_REF_PREFIX)
}

/// [`is_held`] for a merge group: the commit of the group is made here, and the
/// approval is of the head that went into it.
async fn group_is_held(
    db: &DatabaseConnection,
    repository: &repository::Model,
    entry_id: &str,
    group_sha: &str,
) -> Result<bool> {
    let Ok(entry_id) = entry_id.parse() else {
        return Ok(true);
    };
    let Some(entry) = merge_queue_ops::find_by_id(db, repository.id, entry_id).await? else {
        return Ok(true);
    };
    let Some(pr) = pull_request_ops::find_by_id(db, entry.pr_id).await? else {
        return Ok(true);
    };
    // The entry keeps the head of its latest group only. An older group was
    // made of a head nobody can name any more, and no approval is of the
    // group's own commit, so code that needs one is held.
    let head_sha = match (&entry.merge_group_sha, &entry.merge_group_head_sha) {
        (Some(latest), Some(head_sha)) if latest == group_sha => head_sha,
        _ => group_sha,
    };
    Ok(!fork_head_ci_is_approved(db, repository, &pr, head_sha).await?)
}

/// Whether `branch` was made by an import for code from outside, so that a
/// second pull request opened from it is of the same code.
pub(super) async fn is_external(
    db: &DatabaseConnection,
    repo_id: i64,
    branch: &str,
) -> Result<bool> {
    Ok(
        imported_object_ops::is_claimed_branch(db, repo_id, branch).await?
            || pull_request_ops::has_external_with_head(db, repo_id, branch).await?,
    )
}
