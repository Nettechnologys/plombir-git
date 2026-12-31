//! Current authority to publish a private fork through a pull request.
//!
//! Reading a private repository permits a personal snapshot, not an ongoing
//! subscription that publishes later commits into another repository.
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;

use anyhow::Result;
use rg_db::entities::{pull_request, repository};
use rg_db::ops::{pull_request_ops, repo_ops, user_ops};
use sea_orm::DatabaseConnection;

use crate::platform::held_directory::HeldDirectory;

pub(crate) const UNAVAILABLE: &str =
    "head repository is no longer available to the pull request author";

pub(crate) fn unavailable() -> anyhow::Error {
    anyhow::Error::new(crate::error::HeadSourceUnavailable)
}

pub(crate) enum Source {
    SameRepository,
    Available(Box<repository::Model>),
    Unavailable,
}

/// One rule controls opening the channel and continuing to publish into it.
/// Downgrading a private source writer to reader freezes existing PRs too.
pub(crate) async fn may_publish(
    db: &DatabaseConnection,
    repository: &repository::Model,
    author_id: i64,
) -> Result<bool> {
    if repository.deleted_at.is_some() {
        return Ok(false);
    }
    if !repository.is_private {
        return Ok(true);
    }
    // A bot's word is its owner's, so this read asks about them too.
    if user_ops::finalize_standing_credential_owner(db, author_id)
        .await?
        .is_none_or(|user| !user.is_usable())
    {
        return Ok(false);
    }
    crate::repo::service::can_write_repo(db, repository, Some(author_id)).await
}

pub(crate) async fn resolve(db: &DatabaseConnection, pr: &pull_request::Model) -> Result<Source> {
    let Some(id) = pr.head_repo_id else {
        return Ok(Source::SameRepository);
    };
    let Some(repository) = repo_ops::find_by_id(db, id).await? else {
        return Ok(Source::Unavailable);
    };
    if !may_publish(db, &repository, pr.author_id).await? {
        return Ok(Source::Unavailable);
    }
    Ok(Source::Available(Box::new(repository)))
}

/// The directory of a fork that is being read.
pub(super) struct OpenFork {
    repo_id: i64,
    directory: HeldDirectory,
}

impl OpenFork {
    pub(super) fn path(&self) -> &Path {
        self.directory.path()
    }

    #[cfg(all(test, unix))]
    pub(super) fn is_by_name(&self) -> bool {
        self.directory.is_by_name()
    }

    /// Ask to try again when the fork was moved while it was read.
    ///
    /// To be asked once everything is read, of a failure too, and before any of it is
    /// kept or told.
    pub(super) async fn still_in_place(
        &self,
        db: &DatabaseConnection,
        repo_root: &Path,
    ) -> Result<()> {
        if !self.directory.is_by_name() {
            return Ok(());
        }
        let now = crate::repo::service::current_address(db, self.repo_id).await?;
        let now = now.map(|(owner, name)| repo_root.join(owner).join(format!("{name}.git")));
        if now.as_deref() == Some(self.path()) {
            return Ok(());
        }
        Err(crate::error::try_again(
            "the head repository was renamed, transferred or deleted while it was read; \
             try again",
        ))
    }
}

/// Open the directory of `fork`, which the caller has found readable. Everything of a
/// fork is read through what is open here, until the last of it is read: its name can be
/// another repository's by then, and a private one's. Then the caller asks whether it is
/// [`still_in_place`](OpenFork::still_in_place).
pub(super) async fn open(
    db: &DatabaseConnection,
    repo_root: &Path,
    fork: &repository::Model,
) -> Result<OpenFork> {
    let held = crate::repo::reading::hold_directory_of_for_request(db, repo_root, fork.id).await;
    let directory = held.map_err(|error| {
        // It was there a moment ago. Whoever asks again is told what a pull request
        // without its fork is.
        if error.is::<crate::error::NotFound>() {
            crate::error::try_again("the head repository was deleted right now; try again")
        } else {
            error
        }
    })?;
    Ok(OpenFork {
        repo_id: fork.id,
        directory,
    })
}

pub(crate) async fn is_live(db: &DatabaseConnection, pr: &pull_request::Model) -> Result<bool> {
    Ok(!matches!(resolve(db, pr).await?, Source::Unavailable))
}

// Reuse each (source, author) decision only within this synchronization call.
// This is not an authorization lease: diff/CI/merge still resolve independently.
async fn cached_is_live(
    db: &DatabaseConnection,
    pr: &pull_request::Model,
    verdicts: &mut HashMap<(Option<i64>, i64), bool>,
) -> Result<bool> {
    let key = (pr.head_repo_id, pr.author_id);
    if let Some(verdict) = verdicts.get(&key) {
        return Ok(*verdict);
    }
    let verdict = is_live(db, pr).await?;
    verdicts.insert(key, verdict);
    Ok(verdict)
}

/// Move the open pull requests from `head_branch` to `head_sha`.
///
/// `hold` puts the new head of one pull request on a ref that keeps it, right
/// before its row is moved, and says whether the consent to merge it covers that
/// head. It is asked about a branch that is gone (`None`) as well, and only it can
/// tell that the branch was read before the row and has moved on since
/// ([`HeadConsent::Superseded`]). A row whose head could not be held, or whose consent could not be
/// withdrawn, stays at the one it had and is returned as `unheld`, for the caller
/// to try again.
///
/// Frozen rows owe no synchronize event/CI and must not keep the caller's
/// convergence loop retrying; neither do unheld ones. Return only the others.
pub async fn refresh_open_heads<'c, H, F>(
    db: &DatabaseConnection,
    source_repo_id: i64,
    head_branch: &str,
    head_sha: Option<&str>,
    hold: H,
) -> Result<pull_request_ops::OpenHeadShaRefresh>
where
    H: Fn(pull_request::Model) -> F,
    F: Future<Output = Result<HeadConsent<'c>>>,
{
    let prs = pull_request_ops::list_open_with_head(db, source_repo_id, head_branch).await?;
    let mut stale_rows = 0;
    let mut unheld = HashSet::new();
    let mut moved = HashMap::new();
    let mut verdicts = HashMap::new();
    for pr in prs {
        if !cached_is_live(db, &pr, &mut verdicts).await? || pr.head_sha.as_deref() == head_sha {
            continue;
        }
        let pr_id = pr.id;
        let applied = async {
            let consent = hold(pr.clone()).await?;
            move_head(db, &pr, head_sha, consent).await
        }
        .await;
        match applied {
            Ok(Some(_)) => {
                moved.insert(pr_id, pr.head_sha);
            }
            Ok(None) => stale_rows += 1,
            Err(error) => {
                tell_unheld(&error, pr_id);
                unheld.insert(pr_id);
            }
        }
    }
    let mut open_prs = Vec::new();
    for pr in pull_request_ops::list_open_with_head(db, source_repo_id, head_branch).await? {
        if !unheld.contains(&pr.id) && cached_is_live(db, &pr, &mut verdicts).await? {
            open_prs.push(pr);
        }
    }
    Ok(pull_request_ops::OpenHeadShaRefresh {
        open_prs,
        stale_rows,
        unheld,
        moved,
    })
}

/// What a merge met on its way is the fork it fetches from, and not the repository
/// it merges into. In the chain of the error that says so.
#[derive(Debug, thiserror::Error)]
#[error("the fork of the pull request is busy")]
pub(super) struct ForkIsBusy;

/// Whether the consent people gave to merge a pull request covers the head it is
/// about to get.
#[derive(Clone, Copy, Debug)]
pub enum HeadConsent<'c> {
    /// It does, or it is not this caller's to question.
    Stands,
    /// It goes together with the old head.
    Withdrawn {
        cause: super::UnconsentedHeadMove,
        /// Where the ref of a merge group nobody needs any more is.
        repo_root: &'c Path,
    },
    /// It is not going to get that head: the branch is at another one by now.
    Superseded,
}

impl<'c> HeadConsent<'c> {
    pub(crate) fn of(cause: Option<super::UnconsentedHeadMove>, repo_root: &'c Path) -> Self {
        match cause {
            Some(cause) => Self::Withdrawn { cause, repo_root },
            None => Self::Stands,
        }
    }
}

/// Move the row of `pr` to `head_sha`, and withdraw the consent that does not
/// cover it in the same transaction. `None` is a lost compare-and-swap, or a
/// head that would have been one.
pub(super) async fn move_head(
    db: &DatabaseConnection,
    pr: &pull_request::Model,
    head_sha: Option<&str>,
    consent: HeadConsent<'_>,
) -> Result<Option<pull_request_ops::HeadMove>> {
    let recorded = pr.head_sha.as_deref();
    let (cause, repo_root) = match consent {
        HeadConsent::Stands => {
            return pull_request_ops::compare_and_swap_open_head_sha(db, pr.id, recorded, head_sha)
                .await
        }
        HeadConsent::Withdrawn { cause, repo_root } => (cause, repo_root),
        HeadConsent::Superseded => return Ok(None),
    };
    let reason = cause.details().to_string();
    let Some(withdrawn) =
        pull_request_ops::move_open_head_without_consent(db, pr.id, recorded, head_sha, &reason)
            .await?
    else {
        return Ok(None);
    };
    let moved = withdrawn.moved.clone();
    super::service::after_consent_withdrawn(db, repo_root, pr, cause, withdrawn).await;
    Ok(Some(moved))
}

fn tell_unheld(error: &anyhow::Error, pr_id: i64) {
    tracing::error!(
        pr_id,
        error = %format!("{error:#}"),
        "could not move a pull request to its new head; its row stays at the head it had"
    );
}

/// A suggestion can move a branch shared by several PRs. The actor's access
/// says nothing about each other PR author's publication authority. `hold` as
/// for [`refresh_open_heads`].
pub(crate) async fn advance_open_heads<'c, H, F>(
    db: &DatabaseConnection,
    source_repo_id: i64,
    head_branch: &str,
    expected_head: &str,
    new_head: &str,
    hold: H,
) -> Result<u64>
where
    H: Fn(pull_request::Model) -> F,
    F: Future<Output = Result<HeadConsent<'c>>>,
{
    let mut changed = 0;
    let mut verdicts = HashMap::new();
    for pr in pull_request_ops::list_open_with_head(db, source_repo_id, head_branch).await? {
        if pr.head_sha.as_deref() != Some(expected_head)
            || !cached_is_live(db, &pr, &mut verdicts).await?
        {
            continue;
        }
        let moved = async {
            let consent = hold(pr.clone()).await?;
            move_head(db, &pr, Some(new_head), consent).await
        }
        .await;
        match moved {
            Ok(Some(_)) => changed += 1,
            Ok(None) => {}
            Err(error) => tell_unheld(&error, pr.id),
        }
    }
    Ok(changed)
}
