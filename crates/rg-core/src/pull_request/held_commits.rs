//! The commits a pull request needs, kept on refs of the server's own.
//!
//! A pull request outlives its branches: its diff, its reviews and the page of
//! a merge name commits that no branch may hold any more, and `git gc` deletes
//! what no ref holds. Each pull request has, in the repository it is opened
//! against:
//!
//! * `refs/plombir/pr/<id>/head` — its head, a fork's head included;
//! * `refs/plombir/pr/<id>/base` and `/merge` — the tip it was merged onto and
//!   the commit it became, which a merged one's diff is read between;
//! * `refs/plombir/pr/<id>/merged-head` — the head that merge was made from.
//!   `head` may be ahead of it: a push that arrives meanwhile moves that one;
//! * `refs/plombir/pr/<id>/publishing` and `/landed` — how far a merge got
//!   ([`MergeMarks`]);
//! * `refs/plombir/pr/<id>/review/<sha>` — a head that was replaced by one that
//!   does not contain it, or any other commit a review names. Written once and
//!   never moved.
//!
//! `<id>` is the row's id: a number is taken over by an import, an id by
//! nothing. The namespace is one of
//! [`rg_git::ref_advertisement::SERVER_PRIVATE_NAMESPACES`], so no client reads
//! or writes it, and a fork, which copies branches and tags, does not get it.
//!
//! # The ref goes first
//!
//! A row is given a commit once that commit is on a ref, never before: a new
//! head ([`follow_with`]), what a merge is shown from ([`hold_merge`], before
//! the base branch moves), the commit a review names ([`HeldCommit`]). A row
//! whose commit could not be held keeps the one it had, and is tried again.
//!
//! # Whoever is late lets go of nothing
//!
//! Hooks of two pushes, a pull request being opened and the daily pass may write
//! `head` at the same time, each for a row it has read before. So it is replaced
//! only while it is at the commit that was read, and that commit is kept
//! ([`replace_head`]); whoever expected no ref there files theirs beside it
//! ([`file_blocking`]). The refs of a merge have one writer at a time, who has
//! [`crate::operation_lock::Subject::Merge`] of the pull request.
//!
//! [`reconcile`] goes over the rows once a day all the same: for the pull
//! requests older than these refs, the ones an import wrote, and a head whose
//! ref was still a temporary one when the server stopped.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use rg_db::entities::pull_request::Model as PullRequest;
use rg_db::entities::repository::Model as Repository;
use rg_db::ops::pull_request_ops::{self, CommitRole, NamedCommit};
use rg_git::kept_refs;
use sea_orm::DatabaseConnection;

use crate::blocking::change_repository;
use crate::repo::objects;

use super::fork_source::OpenFork;
use super::scratch_ref::ScratchRef;
use super::service::{repository_namespace, resolve_ref_sha, run_fork_fetch};

const PULL_REQUESTS: &str = "refs/plombir/pr/";

/// Commits handed to git in one command when many are missing their refs.
const BATCH: usize = 200;

/// How often a head is tried again that others have replaced meanwhile. Each time
/// takes a push of its own.
const HEAD_WRITES: usize = 8;

/// Pull request numbers one log line names.
const LISTED: usize = 20;

fn refs_of(pr_id: i64) -> String {
    format!("{PULL_REQUESTS}{pr_id}/")
}

fn head_ref(pr_id: i64) -> String {
    format!("{}head", refs_of(pr_id))
}

fn base_ref(pr_id: i64) -> String {
    format!("{}base", refs_of(pr_id))
}

fn merge_ref(pr_id: i64) -> String {
    format!("{}merge", refs_of(pr_id))
}

fn merged_head_ref(pr_id: i64) -> String {
    format!("{}merged-head", refs_of(pr_id))
}

fn reviewed_ref(pr_id: i64, sha: &str) -> String {
    format!("{}review/{sha}", refs_of(pr_id))
}

/// [`file_blocking`] on a thread of its own, which keeps the lock of the running
/// operation until it is done.
async fn file(repo_path: &Path, pr_id: i64, refname: &str, commit: &str) -> Result<()> {
    let (repo_path, refname, commit) = (
        repo_path.to_path_buf(),
        refname.to_string(),
        commit.to_string(),
    );
    change_repository("keeping a commit of a pull request", move || {
        file_blocking(&repo_path, pr_id, &refname, &commit)
    })
    .await
}

/// Keep `commit` on `refname`, which nobody had written when the caller looked. If
/// somebody has since, what they wrote is newer and stays, and `commit` goes where
/// the replaced heads are.
fn file_blocking(repo_path: &Path, pr_id: i64, refname: &str, commit: &str) -> Result<()> {
    if kept_refs::replace_blocking(repo_path, refname, commit, None)? {
        return Ok(());
    }
    let beside = (reviewed_ref(pr_id, commit), commit.to_string());
    kept_refs::keep_all_blocking(repo_path, &[beside])
}

/// [`kept_refs::keep_new_blocking`], in the same way as [`file`].
async fn keep_new(repo_path: &Path, refs: Vec<(String, String)>) -> Result<()> {
    let repo_path = repo_path.to_path_buf();
    change_repository("keeping the commits of a pull request", move || {
        kept_refs::keep_new_blocking(&repo_path, &refs)
    })
    .await
}

/// [`kept_refs::release_blocking`], in the same way.
async fn release(repo_path: &Path, refnames: Vec<String>) -> Result<()> {
    let repo_path = repo_path.to_path_buf();
    change_repository("letting go of the commits of a pull request", move || {
        kept_refs::release_blocking(&repo_path, &refnames)
    })
    .await
}

/// A commit of a pull request that has no row yet, and so no id to file its ref
/// under. Held by a ref of its own until [`Self::settle`] or [`Self::discard`];
/// one a crash leaves behind holds its commit and nothing else.
pub(crate) struct PendingCommit {
    repo_path: PathBuf,
    refname: String,
    pub(super) sha: String,
}

impl PendingCommit {
    /// Hold `sha`, a commit of the repository itself.
    pub(super) async fn local(repo_path: &Path, sha: String) -> Result<Self> {
        let repo_path = repo_path.to_path_buf();
        change_repository("holding a commit for a pull request", move || {
            Self::local_blocking(repo_path, sha)
        })
        .await
    }

    fn local_blocking(repo_path: PathBuf, sha: String) -> Result<Self> {
        let refname = format!("refs/plombir/pending/{}", uuid::Uuid::new_v4().simple());
        kept_refs::keep_all_blocking(&repo_path, &[(refname.clone(), sha.clone())])?;
        Ok(Self {
            repo_path,
            refname,
            sha,
        })
    }

    /// File the commit as the head of the pull request that now has a row.
    pub(super) async fn settle(self, pr_id: i64) {
        self.file_under(pr_id, head_ref(pr_id)).await;
    }

    /// The row stands whatever happens here. A failure leaves the temporary ref
    /// in place, so the commit stays held until [`reconcile`] files it.
    async fn file_under(self, pr_id: i64, refname: String) {
        match file(&self.repo_path, pr_id, &refname, &self.sha).await {
            Ok(()) => self.discard().await,
            Err(error) => tracing::error!(
                %refname,
                held_by = %self.refname,
                error = %format!("{error:#}"),
                "could not write the ref that keeps a commit of a new pull request"
            ),
        }
    }

    /// Leave the commit held although nobody knows whether a row names it.
    pub(super) fn leave(self) {
        tracing::warn!(
            sha = %self.sha,
            held_by = %self.refname,
            "it is not known whether a pull request with this commit exists; it stays held"
        );
    }

    pub(super) async fn discard(self) {
        if let Err(error) = release(&self.repo_path, vec![self.refname]).await {
            tracing::warn!(
                error = %format!("{error:#}"),
                "failed to remove the temporary ref of a pull request's commit"
            );
        }
    }
}

/// The commits an imported pull request may name, held before its rows exist.
pub(crate) struct ImportedCommits {
    held: Vec<(CommitRole, PendingCommit)>,
    own: HashSet<String>,
}

impl ImportedCommits {
    /// Hold what the source names as the `head`, the `base` and the `merge` of
    /// the pull request, as far as the clone brought them, and find out which of
    /// `named` — what the comments say they are about — the head contains. Never
    /// fails the import: a commit that cannot be read or held is left out, and
    /// costs the others nothing.
    pub(crate) async fn hold(
        repo_path: &Path,
        head: Option<&str>,
        base: Option<&str>,
        merge: Option<&str>,
        named: HashSet<String>,
    ) -> Self {
        let mut commits = Self {
            held: Vec::new(),
            own: HashSet::new(),
        };
        let roles = [
            (CommitRole::Head, head),
            (CommitRole::Base, base),
            (CommitRole::Merge, merge),
        ];
        let mut asked = named.clone();
        asked.extend(roles.iter().filter_map(|(_, sha)| sha.map(str::to_string)));
        let present = match kept_refs::present(repo_path, asked.into_iter().collect()).await {
            Ok(present) => present,
            Err(error) => {
                commits.could_not_keep(repo_path, None, &error);
                return commits;
            }
        };
        for (role, sha) in roles {
            let Some(sha) = sha.filter(|sha| present.contains(*sha)) else {
                continue;
            };
            match PendingCommit::local(repo_path, sha.to_string()).await {
                Ok(pending) => commits.held.push((role, pending)),
                Err(error) => commits.could_not_keep(repo_path, Some(sha), &error),
            }
        }
        if let Err(error) = commits.find_own(repo_path, &named, &present).await {
            commits.own.clear();
            commits.could_not_keep(repo_path, head, &error);
        }
        commits
    }

    fn could_not_keep(&self, repo_path: &Path, sha: Option<&str>, error: &anyhow::Error) {
        tracing::warn!(
            repo = %repo_path.display(),
            sha,
            error = %format!("{error:#}"),
            "could not keep a commit of an imported pull request; its diff may be gone one day, \
             and its comments come over without a commit that is not known to be its"
        );
    }

    async fn find_own(
        &mut self,
        repo_path: &Path,
        named: &HashSet<String>,
        present: &HashSet<String>,
    ) -> Result<()> {
        let head = self
            .held
            .iter()
            .find(|(role, _)| *role == CommitRole::Head)
            .map(|(_, pending)| pending.sha.clone());
        let Some(head) = head else {
            return Ok(());
        };
        for sha in named.intersection(present) {
            if *sha == head || kept_refs::is_ancestor(repo_path, sha, &head).await? {
                self.own.insert(sha.clone());
            }
        }
        self.own.insert(head);
        Ok(())
    }

    /// `commit`, if it is one of the pull request's.
    pub(crate) fn own(&self, commit: Option<String>) -> Option<String> {
        commit.filter(|sha| self.own.contains(sha))
    }

    /// File the commits under the pull request that was imported as `number`,
    /// each if the row names it as what it was held for.
    pub(crate) async fn settle(self, db: &DatabaseConnection, repo_id: i64, number: i64) {
        if self.held.is_empty() {
            return;
        }
        let row = pull_request_ops::find_by_repo_and_number(db, repo_id, number).await;
        for (role, pending) in self.held {
            let row = match &row {
                Ok(row) => row.as_ref(),
                Err(_) => {
                    pending.leave();
                    continue;
                }
            };
            let filed = row.and_then(|pr| {
                let (named, refname) = match role {
                    CommitRole::Head => (&pr.head_sha, head_ref(pr.id)),
                    CommitRole::Base => (&pr.base_sha, base_ref(pr.id)),
                    CommitRole::Merge => (&pr.merge_commit_sha, merge_ref(pr.id)),
                    CommitRole::Reviewed => return None,
                };
                (named.as_deref() == Some(pending.sha.as_str())).then_some((pr.id, refname))
            });
            match filed {
                Some((pr_id, refname)) => pending.file_under(pr_id, refname).await,
                // The number was taken, or the source's data was refused.
                None => pending.discard().await,
            }
        }
    }
}

/// Bring `branch` of `fork` into the repository and hold `sha` of it, or whatever the
/// branch points at.
///
/// Whether the pull request may read the fork is the caller's to have asked
/// ([`super::fork_source`]). `private-fork-source-contract-check` names the
/// callers and checks that they did. Nothing is held of a fork that was not
/// [`still_in_place`](OpenFork::still_in_place) afterwards.
pub(super) async fn bring_from_fork(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_path: &Path,
    fork: Arc<OpenFork>,
    branch: &str,
    sha: Option<&str>,
) -> Result<PendingCommit> {
    let (into, fetch_ref, sha) = (
        repo_path.to_path_buf(),
        format!("refs/heads/{branch}"),
        sha.map(str::to_string),
    );
    let from = Arc::clone(&fork);
    let brought = change_repository("fetching a fork's head", move || {
        let scratch = ScratchRef::new(&into);
        let git = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        run_fork_fetch(git, from.path(), &fetch_ref, scratch.name(), &into)
            .and_then(|output| output.ensure_success())
            .context("failed to fetch pull request head branch")?;
        let tip = resolve_ref_sha(&into, scratch.name())?;
        PendingCommit::local_blocking(into, sha.unwrap_or(tip))
    })
    .await;
    if let Err(error) = fork.still_in_place(db, repo_root).await {
        if let Ok(pending) = brought {
            pending.discard().await;
        }
        return Err(error);
    }
    brought
}

/// [`replace_head_blocking`] on a thread that takes the lock of the running
/// operation along.
pub(super) async fn replace_head(
    repo_path: &Path,
    pr_id: i64,
    recorded: Option<&str>,
    sha: &str,
) -> Result<()> {
    let (repo_path, recorded, sha) = (
        repo_path.to_path_buf(),
        recorded.map(str::to_string),
        sha.to_string(),
    );
    change_repository("keeping the head of a pull request", move || {
        replace_head_blocking(&repo_path, pr_id, recorded.as_deref(), &sha)
    })
    .await
}

/// Make `sha` the head that pull request `pr_id` keeps, and go on keeping the
/// one it replaces unless `sha` contains it.
///
/// Whether somebody reviewed the old head is not asked: a review of it may be
/// on its way while the new one arrives.
///
/// Another head written in the meantime is one more that is replaced, whichever of
/// the two was pushed last: the row tells, and this must not lose either.
pub(super) fn replace_head_blocking(
    repo_path: &Path,
    pr_id: i64,
    recorded: Option<&str>,
    sha: &str,
) -> Result<()> {
    replace_head_read_by(repo_path, pr_id, recorded, sha, || {
        held_head_blocking(repo_path, pr_id)
    })
}

fn held_head_blocking(repo_path: &Path, pr_id: i64) -> Result<Option<String>> {
    let head = head_ref(pr_id);
    let held = kept_refs::under_blocking(repo_path, &head)?;
    Ok(held
        .into_iter()
        .find_map(|(name, held)| (name == head).then_some(held)))
}

/// [`replace_head_blocking`], with `read` to find out which head is held. A test
/// has somebody else write one between that and what follows from it.
fn replace_head_read_by(
    repo_path: &Path,
    pr_id: i64,
    recorded: Option<&str>,
    sha: &str,
    mut read: impl FnMut() -> Result<Option<String>>,
) -> Result<()> {
    for _ in 0..HEAD_WRITES {
        let held = read()?;
        let replaced: BTreeSet<&str> = held
            .as_deref()
            .into_iter()
            .chain(recorded)
            .filter(|old| *old != sha)
            .collect();
        keep_replaced_blocking(repo_path, pr_id, &replaced, sha)?;
        if kept_refs::replace_blocking(repo_path, &head_ref(pr_id), sha, held.as_deref())? {
            return Ok(());
        }
    }
    anyhow::bail!(
        "the head of pull request {pr_id} was replaced by others {HEAD_WRITES} times in a row"
    )
}

/// Keep those of the heads that `sha` takes the place of which it does not contain.
///
/// Each for itself, and none is an error: an old head that git has already taken
/// apart must not keep the pull request from ever getting a new one, nor cost it
/// another old one.
fn keep_replaced_blocking(
    repo_path: &Path,
    pr_id: i64,
    replaced: &BTreeSet<&str>,
    sha: &str,
) -> Result<()> {
    if replaced.is_empty() {
        return Ok(());
    }
    let replaced = replaced.iter().map(ToString::to_string).collect();
    for old in kept_refs::present_blocking(repo_path, replaced)? {
        // An unreadable history is one `sha` cannot be said to contain.
        if kept_refs::is_ancestor_blocking(repo_path, &old, sha).unwrap_or(false) {
            continue;
        }
        let refs = [(reviewed_ref(pr_id, &old), old)];
        if let Err(error) = kept_refs::keep_all_blocking(repo_path, &refs) {
            tracing::error!(
                pr_id,
                error = %format!("{error:#}"),
                "could not go on keeping the head a pull request had before"
            );
        }
    }
    Ok(())
}

/// Hold `sha`, the new tip of the branch `pr` is opened from, before the row
/// of `pr` is moved to it. The row stays where it is on an error.
pub(crate) async fn follow_with(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr: &PullRequest,
    sha: &str,
) -> Result<()> {
    let source = super::fork_source::resolve(db, pr).await?;
    let base = rg_db::ops::repo_ops::find_by_id(db, pr.repo_id)
        .await?
        .context("the pull request's repository is gone")?;
    let base_path = path_of(db, repo_root, &base).await?;
    let follow = async {
        match source {
            // A private fork its author may no longer publish from gives nothing:
            // the pull request stays at the head it had.
            super::fork_source::Source::Unavailable => Err(super::fork_source::unavailable()),
            super::fork_source::Source::SameRepository => {
                replace_head(&base_path, pr.id, pr.head_sha.as_deref(), sha).await
            }
            super::fork_source::Source::Available(fork) => {
                let head = head_ref(pr.id);
                let held = kept_refs::under(&base_path, &head).await?;
                if held.contains(&(head, sha.to_string())) {
                    return Ok(());
                }
                let fork = Arc::new(super::fork_source::open(db, repo_root, &fork).await?);
                let branch = &pr.head_branch;
                let pending =
                    bring_from_fork(db, repo_root, &base_path, fork, branch, Some(sha)).await?;
                let replaced = replace_head(&base_path, pr.id, pr.head_sha.as_deref(), sha).await;
                pending.discard().await;
                replaced
            }
        }
    };
    objects::while_kept(repo_root, base.id, follow).await
}

async fn path_of(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &Repository,
) -> Result<PathBuf> {
    let namespace = repository_namespace(db, repository).await?;
    Ok(repo_root.join(format!("{namespace}/{}.git", repository.name)))
}

/// Hold what a merge is shown from — the tip it is made onto, its head and the
/// commit it becomes — before the base branch moves to that commit. An error here
/// is a merge that does not happen.
///
/// Blocking: the merge calls it between writing the commit and publishing it.
pub(super) fn hold_merge(
    repo_path: &Path,
    pr_id: i64,
    base: &str,
    head: &str,
    merge: &str,
) -> Result<()> {
    kept_refs::keep_all_blocking(
        repo_path,
        &[
            (merge_ref(pr_id), merge.to_string()),
            (base_ref(pr_id), base.to_string()),
            (merged_head_ref(pr_id), head.to_string()),
        ],
    )
    .context("hold the commits of a merge before it is published")
}

/// What an attempt to merge says about itself where a crash cannot take it back.
///
/// The row says `merging` from the claim on, and the base branch may be rewritten
/// or deleted before anybody looks at what a dead server left. These two refs,
/// both at the commit the merge makes, tell its fate without the branch:
///
/// * neither — the branch was not touched;
/// * `publishing` alone — the server stopped as it moved the branch;
/// * `landed` — the branch moved, whatever it points at by now.
///
/// Git has no way to change two refs in one step that a crash cannot divide. So
/// `publishing` is there before the branch moves and `landed` only after it, and
/// what lies between them is a state of its own ([`MergeOutcome::Unknown`]).
///
/// They are for whoever comes after a crash. The attempt itself knows more, and
/// `publishing` can outlast it where a lock is in the way of its removal: every clone
/// of these marks tells whether the branch may have moved.
#[derive(Clone)]
pub(super) struct MergeMarks {
    repo_path: PathBuf,
    pub(super) publishing: String,
    pub(super) landed: String,
    may_have_moved: Arc<AtomicBool>,
}

impl MergeMarks {
    pub(super) fn of(repo_path: &Path, pr_id: i64) -> Self {
        Self {
            repo_path: repo_path.to_path_buf(),
            publishing: format!("{}publishing", refs_of(pr_id)),
            landed: format!("{}landed", refs_of(pr_id)),
            may_have_moved: Arc::default(),
        }
    }

    /// `merge` is about to be pushed to the base branch.
    pub(super) fn begin(&self, merge: &str) -> Result<()> {
        kept_refs::keep_all_blocking(
            &self.repo_path,
            &[(self.publishing.clone(), merge.to_string())],
        )
        .context("write down that a merge is about to be published")?;
        self.moves_the_branch();
        Ok(())
    }

    /// From here on an error does not say that the base branch stayed.
    pub(super) fn moves_the_branch(&self) {
        self.may_have_moved.store(true, Ordering::SeqCst);
    }

    /// The base branch is known to have stayed where it was.
    pub(super) fn refused(&self) {
        self.may_have_moved.store(false, Ordering::SeqCst);
        self.clear();
    }

    pub(super) fn may_have_moved_the_branch(&self) -> bool {
        self.may_have_moved.load(Ordering::SeqCst)
    }

    /// The push went through. The merge stands even if that cannot be written
    /// down: `publishing` goes on saying that it may have.
    pub(super) fn land(&self, merge: &str) {
        match kept_refs::keep_all_blocking(
            &self.repo_path,
            &[(self.landed.clone(), merge.to_string())],
        ) {
            Ok(()) => self.clear(),
            Err(error) => tracing::error!(
                mark = %self.landed,
                merge,
                error = %format!("{error:#}"),
                "could not write down that a merge reached the base branch"
            ),
        }
    }

    /// Nothing is under way any more: `landed` is written, or the branch is
    /// known not to have moved.
    pub(super) fn clear(&self) {
        if let Err(error) =
            kept_refs::release_blocking(&self.repo_path, std::slice::from_ref(&self.publishing))
        {
            tracing::warn!(
                mark = %self.publishing,
                error = %format!("{error:#}"),
                "could not remove the mark of a merge that is no longer under way"
            );
        }
    }
}

/// Forget what earlier attempts to merge an open pull request left behind, so
/// that whatever is found later is of the next one. Runs in the scope of that
/// attempt's lock, which is held until the refs are gone.
pub(super) async fn forget_merge_attempts(repo_path: &Path, pr_id: i64) -> Result<()> {
    let marks = MergeMarks::of(repo_path, pr_id);
    let of_a_merge = [
        merge_ref(pr_id),
        base_ref(pr_id),
        merged_head_ref(pr_id),
        marks.publishing,
        marks.landed,
    ];
    let left: Vec<String> = kept_refs::under(repo_path, &refs_of(pr_id))
        .await?
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| of_a_merge.contains(name))
        .collect();
    release(repo_path, left).await
}

/// A merge that reached the base branch.
pub(super) struct LandedMerge {
    /// The tip it was made onto: what the merged pull request is diffed from, and
    /// the `before` of the ref move its hooks are told about.
    pub(super) base: Option<String>,
    /// The commit it was made from.
    pub(super) head: Option<String>,
    pub(super) merge: String,
    /// Whether the branch still holds it.
    pub(super) on_branch: bool,
}

/// What became of a merge that was claimed and whose row was not settled.
pub(super) enum MergeOutcome {
    Landed(LandedMerge),
    NotPublished,
    /// It may have taken place and the branch have been changed since. Neither
    /// merging again nor calling it merged is right for both cases.
    Unknown,
}

/// What the refs say of the merge that `pr` was last claimed for. Nobody may be
/// at work on it.
pub(super) async fn merge_outcome(repo_path: &Path, pr: &PullRequest) -> Result<MergeOutcome> {
    let marks = MergeMarks::of(repo_path, pr.id);
    let mut refs: HashMap<String, String> = kept_refs::under(repo_path, &refs_of(pr.id))
        .await?
        .into_iter()
        .collect();
    let landed = refs.remove(&marks.landed);
    let has_landed = landed.is_some();
    let Some(merge) = landed.or_else(|| refs.remove(&marks.publishing)) else {
        return Ok(MergeOutcome::NotPublished);
    };
    let on_branch = match branch_tip(repo_path, &pr.base_branch).await? {
        Some(tip) => kept_refs::is_ancestor(repo_path, &merge, &tip).await?,
        None => false,
    };
    if !has_landed && !on_branch {
        return Ok(MergeOutcome::Unknown);
    }
    Ok(MergeOutcome::Landed(LandedMerge {
        base: refs.remove(&base_ref(pr.id)),
        head: refs.remove(&merged_head_ref(pr.id)),
        merge,
        on_branch,
    }))
}

async fn branch_tip(repo_path: &Path, branch: &str) -> Result<Option<String>> {
    let (repo_path, branch) = (repo_path.to_path_buf(), branch.to_string());
    crate::blocking::run_blocking_git("read a branch", move || {
        crate::repo::service::try_get_branch_sha(&repo_path, &branch)
    })
    .await
}

/// A commit a review or a comment may name: one of the pull request's own, on
/// a ref that keeps it. [`Self::of`] is the only way to get one from a request.
#[derive(Clone, Debug)]
pub struct HeldCommit(String);

impl HeldCommit {
    /// `sha` as a commit of `pr`: its head, one its head contains, one of a head
    /// that was replaced, or one of the two that a merged one is shown between.
    /// Anything else is the caller's mistake.
    pub async fn of(
        db: &DatabaseConnection,
        repo_root: &Path,
        pr: &PullRequest,
        sha: &str,
    ) -> Result<Self> {
        // The row was given its head after the head was held; and what is said
        // without naming a commit is said about this one, unchecked.
        if pr.head_sha.as_deref() == Some(sha) {
            return Ok(Self(sha.to_string()));
        }
        let refusal = || {
            crate::error::invalid_request(
                "commit_id must be the full id of a commit of this pull request",
            )
        };
        gix::ObjectId::from_hex(sha.as_bytes()).map_err(|_| refusal())?;
        let repository = rg_db::ops::repo_ops::find_by_id(db, pr.repo_id)
            .await?
            .context("the pull request's repository is gone")?;
        let repo_path = path_of(db, repo_root, &repository).await?;
        // Without a ref for its head it is older than these refs, or imported,
        // and the daily pass has not been here yet.
        let head = head_ref(pr.id);
        let mut refs = kept_refs::under(&repo_path, &refs_of(pr.id)).await?;
        if !refs.iter().any(|(name, _)| *name == head) {
            hold_rows_of(db, repo_root, &repo_path, &repository, Some(pr.id)).await?;
            refs = kept_refs::under(&repo_path, &refs_of(pr.id)).await?;
        }
        // These two and not what they contain, which is the base branch's.
        let shown_between = [pr.base_sha.as_deref(), pr.merge_commit_sha.as_deref()];
        if shown_between.contains(&Some(sha)) && refs.iter().any(|(_, held)| held == sha) {
            return Ok(Self(sha.to_string()));
        }
        if is_in_a_head(&repo_path, pr.id, sha).await?
            // Pushed a moment ago: the row is still to follow the branch.
            || (pr.state == "open" && pushed_since(db, repo_root, &repo_path, pr, sha).await?)
        {
            return Ok(Self(sha.to_string()));
        }
        Err(refusal())
    }

    pub(crate) fn sha(&self) -> &str {
        &self.0
    }

    pub fn into_sha(self) -> String {
        self.0
    }
}

/// Whether a head the pull request has or had is `sha` or contains it. The refs
/// of its merge do not count: the base branch's whole history is behind them.
async fn is_in_a_head(repo_path: &Path, pr_id: i64, sha: &str) -> Result<bool> {
    let heads = vec![head_ref(pr_id), format!("{}review/", refs_of(pr_id))];
    Ok(kept_refs::present(repo_path, vec![sha.to_string()])
        .await?
        .contains(sha)
        && kept_refs::any_contains(repo_path, heads, sha).await?)
}

/// Whether `sha` is on the branch `pr` is opened from now; held if it is.
async fn pushed_since(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_path: &Path,
    pr: &PullRequest,
    sha: &str,
) -> Result<bool> {
    let fork = match super::fork_source::resolve(db, pr).await? {
        super::fork_source::Source::Unavailable => return Ok(false),
        super::fork_source::Source::SameRepository => None,
        super::fork_source::Source::Available(fork) => {
            Some(super::fork_source::open(db, repo_root, &fork).await?)
        }
    };
    let source = fork.as_ref().map_or(repo_path, |fork| fork.path());
    let tip = tip_containing(source, &pr.head_branch, sha).await;
    if let Some(fork) = &fork {
        fork.still_in_place(db, repo_root).await?;
    }
    let Some(tip) = tip? else {
        return Ok(false);
    };
    follow_with(db, repo_root, pr, &tip).await?;
    Ok(true)
}

/// The tip of `branch` in the repository at `source`, if it is `sha` or contains it.
async fn tip_containing(source: &Path, branch: &str, sha: &str) -> Result<Option<String>> {
    let Some(tip) = branch_tip(source, branch).await? else {
        return Ok(None);
    };
    let there = kept_refs::present(source, vec![sha.to_string()]).await?;
    let contained = there.contains(sha) && kept_refs::is_ancestor(source, sha, &tip).await?;
    Ok(contained.then_some(tip))
}

/// Stop keeping the commits of a pull request whose row is gone.
///
/// After the row, never before it: a merge that wins the race against the
/// deletion needs them. Refs left here by a failure hold commits nobody is
/// shown. `repo_id` is looked up again: it may have been renamed since the pull
/// request was found.
pub(crate) async fn forget(db: &DatabaseConnection, repo_root: &Path, repo_id: i64, pr_id: i64) {
    let released = async {
        let held = crate::repo::reading::hold_directory_of(db, repo_root, repo_id).await?;
        // The thread has the directory: it stays open until the refs are gone, whoever
        // waits for that.
        change_repository("letting go of the commits of a pull request", move || {
            let refs = kept_refs::under_blocking(held.path(), &refs_of(pr_id))?;
            let names: Vec<_> = refs.into_iter().map(|(name, _)| name).collect();
            kept_refs::release_blocking(held.path(), &names)
        })
        .await
    }
    .await;
    if let Err(error) = released {
        tracing::warn!(
            pr_id,
            error = %format!("{error:#}"),
            "the refs of a deleted pull request could not be removed; its commits stay"
        );
    }
}

/// Put every commit the pull requests of `repository` name on a ref of theirs,
/// and log the ones that could not be. Then remove the scratch refs that are left
/// of an operation whose process died: until then one may be all that holds a head.
pub async fn reconcile(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &Repository,
) -> Result<()> {
    let repo_path = path_of(db, repo_root, repository).await?;
    let settled = hold_rows_of(db, repo_root, &repo_path, repository, None).await?;
    settled.report(repository);
    if !settled.failed.is_empty() {
        return Ok(());
    }
    super::scratch_ref::sweep(&repo_path)
        .await
        .context("remove the scratch refs a process has left behind")
}

/// What one pass over a repository's pull requests found.
#[derive(Debug, Default)]
struct Settled {
    /// Commits put on a ref by this pass.
    held: usize,
    /// Pull requests naming a commit that is nowhere any more.
    lost: BTreeSet<i64>,
    /// Pull requests with a commit that is, or may be, still there and could
    /// not be put on a ref, with the first reason.
    failed: BTreeSet<i64>,
    first_failure: Option<String>,
}

impl Settled {
    fn fail(&mut self, number: i64, error: &anyhow::Error) {
        self.failed.insert(number);
        self.first_failure
            .get_or_insert_with(|| format!("#{number}: {error:#}"));
    }

    fn report(&self, repository: &Repository) {
        let listed = |numbers: &BTreeSet<i64>| -> Vec<i64> {
            numbers.iter().copied().take(LISTED).collect()
        };
        if self.held > 0 {
            tracing::info!(
                repo_id = repository.id,
                commits = self.held,
                "put commits that pull requests name on refs that keep them"
            );
        }
        if !self.lost.is_empty() {
            tracing::warn!(
                repo_id = repository.id,
                pull_requests = self.lost.len(),
                numbers = ?listed(&self.lost),
                "pull requests name commits this repository no longer holds; \
                 their diffs or reviews cannot be shown in full"
            );
        }
        if !self.failed.is_empty() {
            tracing::error!(
                repo_id = repository.id,
                pull_requests = self.failed.len(),
                numbers = ?listed(&self.failed),
                error = self.first_failure.as_deref().unwrap_or_default(),
                "could not keep every commit that pull requests name; the next pass tries again"
            );
        }
    }
}

/// Put every commit the pull requests of `repository` name on one of their
/// refs; only those of `only`, if given. Only adds: a ref that is there is
/// right, or is ahead of its row.
async fn hold_rows_of(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_path: &Path,
    repository: &Repository,
    only: Option<i64>,
) -> Result<Settled> {
    let hold = hold_rows_in_place(db, repo_root, repo_path, repository, only);
    objects::while_kept(repo_root, repository.id, hold).await
}

/// [`hold_rows_of`], under the lock that keeps the objects of the repository.
async fn hold_rows_in_place(
    db: &DatabaseConnection,
    repo_root: &Path,
    repo_path: &Path,
    repository: &Repository,
    only: Option<i64>,
) -> Result<Settled> {
    let mut settled = Settled::default();
    // The rows first. A pull request that appears after them is held by
    // whoever writes it.
    let mut named = pull_request_ops::commits_named_in_repo(db, repository.id).await?;
    named.retain(|commit| only.is_none_or(|pr_id| commit.pr_id == pr_id));
    if named.is_empty() {
        return Ok(settled);
    }
    let mut names = HashSet::new();
    let mut held = HashSet::new();
    for (name, sha) in kept_refs::under(repo_path, PULL_REQUESTS).await? {
        if let Some(pr_id) = pr_of(&name) {
            held.insert((pr_id, sha));
        }
        names.insert(name);
    }
    let missing: Vec<NamedCommit> = named
        .into_iter()
        // A client may have reviewed "commit" `abc`. That names no object, so
        // there is none to keep.
        .filter(|commit| gix::ObjectId::from_hex(commit.sha.as_bytes()).is_ok())
        // Also drops the second of two rows that name the same commit.
        .filter(|commit| held.insert((commit.pr_id, commit.sha.clone())))
        .collect();
    if missing.is_empty() {
        return Ok(settled);
    }

    let present = kept_refs::present(
        repo_path,
        missing.iter().map(|commit| commit.sha.clone()).collect(),
    )
    .await?;
    let mut batch: Vec<(NamedCommit, String)> = Vec::new();
    for commit in missing {
        if present.contains(&commit.sha) {
            let canonical = match commit.role {
                CommitRole::Head => head_ref(commit.pr_id),
                CommitRole::Base => base_ref(commit.pr_id),
                CommitRole::Merge => merge_ref(commit.pr_id),
                CommitRole::Reviewed => reviewed_ref(commit.pr_id, &commit.sha),
            };
            let name = if names.insert(canonical.clone()) {
                canonical
            } else {
                reviewed_ref(commit.pr_id, &commit.sha)
            };
            batch.push((commit, name));
            continue;
        }
        if commit.role == CommitRole::Head {
            match head_still_in_a_fork(db, repo_root, commit.pr_id, &commit.sha).await {
                Ok(true) => {
                    settled.held += 1;
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    settled.fail(commit.number, &error);
                    continue;
                }
            }
        }
        settled.lost.insert(commit.number);
    }

    file_missing(repo_path, &batch, &mut settled).await;
    Ok(settled)
}

/// Put each commit on the ref that was missing when somebody looked, as
/// [`file_blocking`] does.
async fn file_missing(repo_path: &Path, missing: &[(NamedCommit, String)], settled: &mut Settled) {
    for batch in missing.chunks(BATCH) {
        let refs: Vec<(String, String)> = batch
            .iter()
            .map(|(commit, name)| (name.clone(), commit.sha.clone()))
            .collect();
        if keep_new(repo_path, refs.clone()).await.is_ok() {
            settled.held += refs.len();
            continue;
        }
        // One commit with a hole in its history, or one ref written since, must
        // not leave the others without theirs.
        for ((commit, _), (name, sha)) in batch.iter().zip(&refs) {
            match file(repo_path, commit.pr_id, name, sha).await {
                Ok(()) => settled.held += 1,
                Err(error) => settled.fail(commit.number, &error),
            }
        }
    }
}

/// An open pull request whose recorded head is not the tip of its branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaggingHead {
    pub(crate) pr_id: i64,
    /// The repository and the branch the pull request is opened from.
    pub(crate) source_id: i64,
    pub(crate) branch: String,
    pub(crate) recorded: Option<String>,
    pub(crate) tip: String,
}

/// The open pull requests of `repository` that lag behind their branches. One
/// whose branch is gone, or whose source may not be read any more, does not:
/// it stays at the head it has.
pub(crate) async fn lagging_heads(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &Repository,
) -> Result<Vec<LaggingHead>> {
    let mut lagging = Vec::new();
    for pr in pull_request_ops::list_open_in_repo(db, repository.id).await? {
        // One unreadable repository must not hide the others' pull requests.
        let read = async {
            let Some(source) = readable_source(db, repo_root, repository, &pr).await? else {
                return Ok(None);
            };
            let tip = source.tip(db, repo_root, &pr.head_branch).await?;
            Ok(tip.map(|tip| (source.repo_id, tip)))
        };
        let tip = match read.await {
            Ok(tip) => tip,
            Err(error) if rg_db::is_database_error(&error) => return Err(error),
            Err(error) => {
                tracing::warn!(
                    pr_id = pr.id,
                    error = %format!("{error:#}"),
                    "could not read the branch of an open pull request"
                );
                continue;
            }
        };
        let Some((source_id, tip)) =
            tip.filter(|(_, tip)| pr.head_sha.as_deref() != Some(tip.as_str()))
        else {
            continue;
        };
        lagging.push(LaggingHead {
            pr_id: pr.id,
            source_id,
            branch: pr.head_branch,
            recorded: pr.head_sha,
            tip,
        });
    }
    Ok(lagging)
}

/// The repository a pull request is opened from.
struct HeadSource {
    repo_id: i64,
    at: SourceAt,
}

enum SourceAt {
    /// The pull request's own repository.
    Here(PathBuf),
    Fork(OpenFork),
}

impl HeadSource {
    /// The commit `branch` points at.
    async fn tip(
        &self,
        db: &DatabaseConnection,
        repo_root: &Path,
        branch: &str,
    ) -> Result<Option<String>> {
        match &self.at {
            SourceAt::Here(path) => branch_tip(path, branch).await,
            SourceAt::Fork(fork) => {
                let tip = branch_tip(fork.path(), branch).await;
                fork.still_in_place(db, repo_root).await?;
                tip
            }
        }
    }
}

/// `None` when `pr`, one of `repository`, may not read its source any more.
async fn readable_source(
    db: &DatabaseConnection,
    repo_root: &Path,
    repository: &Repository,
    pr: &PullRequest,
) -> Result<Option<HeadSource>> {
    Ok(match super::fork_source::resolve(db, pr).await? {
        super::fork_source::Source::Unavailable => None,
        super::fork_source::Source::SameRepository => Some(HeadSource {
            repo_id: repository.id,
            at: SourceAt::Here(path_of(db, repo_root, repository).await?),
        }),
        super::fork_source::Source::Available(fork) => Some(HeadSource {
            repo_id: fork.id,
            at: SourceAt::Fork(super::fork_source::open(db, repo_root, &fork).await?),
        }),
    })
}

/// How often a pull request that others move as well is looked at again.
const FOLLOW_ATTEMPTS: usize = 4;

/// Outcome of reconciling a reopened pull request with the tip of its head branch.
pub(super) enum FollowOpened {
    /// This call itself moved the pull request row to a new tip commit.
    Moved(pull_request_ops::HeadMove),
    /// The pull request is already open at its verified readable branch tip
    /// (for example, a delayed push hook advanced it immediately after reopen
    /// committed). Callers should hand this verified head to `reopened` CI
    /// without emitting a duplicate `synchronize` webhook.
    AlreadyAtTip { head_sha: String },
    /// The pull request is no longer open, its head source is unreadable, or
    /// its head branch no longer exists.
    Unavailable,
}

#[cfg(test)]
tokio::task_local! {
    static AFTER_FOLLOW_OPENED_MOVE_HOOK: crate::repo::service::AfterWriteCheckHook;
}

#[cfg(test)]
pub(super) async fn with_after_follow_opened_move_hook<F, T>(
    hook: crate::repo::service::AfterWriteCheckHook,
    fut: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    AFTER_FOLLOW_OPENED_MOVE_HOOK.scope(hook, fut).await
}

#[cfg(test)]
async fn run_after_follow_opened_move_hook() {
    let hook = AFTER_FOLLOW_OPENED_MOVE_HOOK
        .try_with(std::sync::Arc::clone)
        .ok();
    if let Some(hook) = hook {
        hook().await;
    }
}

/// Bring a pull request that was opened again to the tip of its branch.
/// The hooks of a push look for the open ones only.
///
/// To be called once the row says `open`: a push after the look at the branch finds
/// it like that. It stays at the head it has where [`lagging_heads`] would leave
/// it: without its branch, or without the right to read it.
pub(super) async fn follow_opened(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr_id: i64,
) -> Result<FollowOpened> {
    for _ in 0..FOLLOW_ATTEMPTS {
        let Some(pr) = pull_request_ops::find_by_id(db, pr_id)
            .await?
            .filter(|pr| pr.state == "open")
        else {
            return Ok(FollowOpened::Unavailable);
        };
        let repository = rg_db::ops::repo_ops::find_by_id(db, pr.repo_id)
            .await?
            .context("the pull request's repository is gone")?;
        let Some(source) = readable_source(db, repo_root, &repository, &pr).await? else {
            return Ok(FollowOpened::Unavailable);
        };
        let Some(tip) = source.tip(db, repo_root, &pr.head_branch).await? else {
            return Ok(FollowOpened::Unavailable);
        };
        if pr.head_sha.as_deref() == Some(tip.as_str()) {
            return Ok(FollowOpened::AlreadyAtTip { head_sha: tip });
        }
        follow_with(db, repo_root, &pr, &tip).await?;
        let cause = super::service::recorded_head_move(
            db,
            &pr,
            source.repo_id,
            &format!("refs/heads/{}", pr.head_branch),
            &tip,
            true,
        )
        .await;
        let consent = super::fork_source::HeadConsent::of(cause, repo_root);
        if let Some(moved) = super::fork_source::move_head(db, &pr, Some(&tip), consent).await? {
            #[cfg(test)]
            run_after_follow_opened_move_hook().await;
            return Ok(FollowOpened::Moved(moved));
        }
    }
    anyhow::bail!("others kept moving the pull request")
}

fn pr_of(refname: &str) -> Option<i64> {
    refname
        .strip_prefix(PULL_REQUESTS)?
        .split('/')
        .next()?
        .parse()
        .ok()
}

/// The head of an open pull request from a fork that was never fetched here:
/// bring it over and hold it. `false` when the fork does not have it either,
/// or may not be read for this pull request.
async fn head_still_in_a_fork(
    db: &DatabaseConnection,
    repo_root: &Path,
    pr_id: i64,
    sha: &str,
) -> Result<bool> {
    let Some(pr) = pull_request_ops::find_by_id(db, pr_id).await? else {
        return Ok(false);
    };
    let super::fork_source::Source::Available(fork) = super::fork_source::resolve(db, &pr).await?
    else {
        return Ok(false);
    };
    let held = super::fork_source::open(db, repo_root, &fork).await?;
    let tip = tip_containing(held.path(), &pr.head_branch, sha).await;
    held.still_in_place(db, repo_root).await?;
    if tip?.is_none() {
        return Ok(false);
    }
    follow_with(db, repo_root, &pr, sha).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait, NotSet, Set};

    use super::*;

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = rg_git::cli_gateway::global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(repo))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout_str().trim().to_string()
    }

    fn commit(bare: &Path, parent: Option<&str>, message: &str) -> String {
        let tree = git(bare, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
        let mut args = vec!["-c", "user.name=test", "-c", "user.email=test@example.com"];
        args.extend(["commit-tree", &tree, "-m", message]);
        args.extend(parent.iter().flat_map(|parent| ["-p", *parent]));
        git(bare, &args)
    }

    fn bare_repository(root: &Path) -> PathBuf {
        let bare = root.join("repo.git");
        git(root, &["init", "--bare", "-q", bare.to_str().unwrap()]);
        bare
    }

    /// The pull request whose refs the tests below write.
    const PR: i64 = 7;

    fn is_held(bare: &Path, commit: &str) -> bool {
        let contains = format!("--contains={commit}");
        !git(bare, &["for-each-ref", &contains, &refs_of(PR)]).is_empty()
    }

    /// The repository `base` beside the two, with a pull request from the branch
    /// `feature-1` of `app`, which `other` has as well. And the tips of that branch: the
    /// fork's, and the other one's.
    #[cfg(unix)]
    async fn a_fork_and_another() -> (
        crate::test_support::TwoRepositories,
        PullRequest,
        [String; 2],
    ) {
        let repos = crate::test_support::TwoRepositories::new().await;
        let (db, root) = (&repos.db, repos.root.path());
        let base = rg_db::entities::repository::ActiveModel {
            id: NotSet,
            name: Set("base".to_string()),
            ..repos.app.clone().into()
        };
        let base = rg_db::ops::repo_ops::create(db, base).await.unwrap();
        let mut tips = Vec::new();
        for name in ["app", "other", "base"] {
            let bare = repos.at(name);
            git(root, &["init", "--bare", "-q", bare.to_str().unwrap()]);
            let sha = commit(&bare, None, name);
            git(&bare, &["update-ref", "refs/heads/feature-1", &sha]);
            tips.push(sha);
        }
        let author = repos.app.owner_id;
        let pr = merged_row(db, base.id, author, 1, [&tips[2]; 3]).await;
        let mut pr: rg_db::entities::pull_request::ActiveModel =
            pull_request_ops::find_by_id(db, pr)
                .await
                .unwrap()
                .unwrap()
                .into();
        pr.state = Set("open".to_string());
        pr.head_repo_id = Set(Some(repos.app.id));
        let pr = pr.update(db).await.unwrap();
        tips.truncate(2);
        (repos, pr, tips.try_into().unwrap())
    }

    /// The name of a fork is a private repository's just while the fork is read, and the
    /// fork has it again by the time that is over. Not an object of the other one gets
    /// into the pull request's repository.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_head_is_not_brought_from_whoever_has_the_name_of_the_fork() {
        use crate::test_support::AwaitedFile;

        let (repos, pr, [forks, others]) = a_fork_and_another().await;
        let (db, root) = (repos.db.clone(), repos.root.path().to_path_buf());
        let base = repos.at("base");

        let of_base = AwaitedFile::head(&base);
        let of_other = AwaitedFile::packed_refs(&repos.at("other"));
        let (pr_id, sha) = (pr.id, forks.clone());
        let mut following =
            tokio::spawn(async move { follow_with(&db, &root, &pr, &sha).await.map(drop) });
        let pipe = of_base.opened(&base).await;
        repos.swap().await;
        of_base.give(pipe, &base).await;
        let in_its_place = repos.at("app");
        tokio::select! {
            pipe = of_other.opened(&in_its_place) => {
                repos.swap_back().await;
                of_other.give(pipe, &repos.at("other")).await;
                following.await.unwrap().ok();
            }
            followed = &mut following => followed.unwrap().unwrap(),
        }

        let brought = kept_refs::present(&base, vec![others, forks.clone()])
            .await
            .unwrap();
        assert_eq!(brought, HashSet::from([forks.clone()]));
        assert_eq!(held_head_blocking(&base, pr_id).unwrap(), Some(forks));
    }

    /// A fork is renamed once it was opened. Its head is held, or the caller is asked to
    /// try again and nothing is.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_head_is_held_while_the_fork_is_renamed() {
        let (repos, pr, [forks, _]) = a_fork_and_another().await;
        let (db, root) = (&repos.db, repos.root.path());
        let fork = super::super::fork_source::open(db, root, &repos.app).await;
        let fork = Arc::new(fork.unwrap());
        let by_name = fork.is_by_name();
        assert_eq!(by_name, cfg!(not(target_os = "linux")));

        repos.swap().await;
        let base = repos.at("base");
        let brought = bring_from_fork(db, root, &base, fork, &pr.head_branch, None).await;

        if by_name {
            let refused = brought.map(|held| held.sha).unwrap_err();
            assert!(refused.is::<crate::error::TryAgain>(), "{refused:#}");
        } else {
            let held = brought.unwrap();
            assert_eq!(held.sha, forks);
            held.discard().await;
        }
        assert_eq!(git(&base, &["for-each-ref", "refs/plombir/"]), "");
    }

    /// A fork is renamed while the branch of a pull request is read. The answer is the
    /// fork's, or that it has to be asked again.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_branch_of_a_pull_request_is_read_from_its_fork() {
        let (repos, pr, [forks, _]) = a_fork_and_another().await;
        let (db, root) = (repos.db.clone(), repos.root.path().to_path_buf());
        for what in ["source", "pushed", "missing"] {
            let of_fork = crate::test_support::AwaitedFile::head(&repos.at("app"));
            let (db, root, base) = (db.clone(), root.clone(), repos.at("base"));
            let (pr, sha) = (pr.clone(), forks.clone());
            let reading = tokio::spawn(async move {
                match what {
                    "source" => {
                        let here = rg_db::ops::repo_ops::find_by_id(&db, pr.repo_id).await?;
                        let source = readable_source(&db, &root, &here.unwrap(), &pr).await?;
                        let tip = source.unwrap().tip(&db, &root, &pr.head_branch).await?;
                        Ok(tip == Some(sha))
                    }
                    "pushed" => pushed_since(&db, &root, &base, &pr, &sha).await,
                    _ => head_still_in_a_fork(&db, &root, pr.id, &sha).await,
                }
            });
            let pipe = of_fork.opened(&repos.at("app")).await;
            repos.swap().await;
            of_fork.give(pipe, &repos.at("gone")).await;

            let read = reading.await.unwrap();
            if cfg!(target_os = "linux") {
                assert!(read.unwrap(), "{what}: it is the fork's");
            } else {
                let refused = read.unwrap_err();
                assert!(
                    refused.is::<crate::error::TryAgain>(),
                    "{what}: {refused:#}"
                );
            }
            repos.swap_back().await;
        }
    }

    /// The refs of a pull request are those of the repository it was in, whatever has
    /// the name of that by now.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_pull_request_is_forgotten_where_its_repository_is() {
        let repos = crate::test_support::TwoRepositories::new().await;
        let mut heads = Vec::new();
        for name in ["app", "other"] {
            let bare = repos.at(name);
            git(
                repos.root.path(),
                &["init", "--bare", "-q", bare.to_str().unwrap()],
            );
            let head = commit(&bare, None, name);
            replace_head_blocking(&bare, PR, None, &head).unwrap();
            heads.push(head);
        }
        repos.swap().await;

        forget(&repos.db, repos.root.path(), repos.app.id, PR).await;

        assert_eq!(held_head_blocking(&repos.at("gone"), PR).unwrap(), None);
        assert!(
            is_held(&repos.at("app"), &heads[1]),
            "another's was let go of"
        );
    }

    /// Two pushes follow each other, and what the first one owes is late: it has
    /// read which head is held when the second one replaces that. Whichever of the
    /// two is the head then, neither is let go of.
    #[test]
    fn a_head_written_between_the_look_and_the_write_stays_held() {
        for rewritten in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let bare = bare_repository(temp.path());
            let first = commit(&bare, None, "first");
            let second = commit(&bare, Some(&first), "second");
            let onto = if rewritten { &first } else { &second };
            let third = commit(&bare, Some(onto), "third");
            replace_head_blocking(&bare, PR, None, &first).unwrap();

            let mut reads = 0;
            replace_head_read_by(&bare, PR, Some(&first), &second, || {
                let held = held_head_blocking(&bare, PR);
                if reads == 0 {
                    replace_head_blocking(&bare, PR, Some(&first), &third).unwrap();
                }
                reads += 1;
                held
            })
            .unwrap();

            assert!(
                is_held(&bare, &third),
                "nothing holds the head that was written meanwhile, rewritten: {rewritten}"
            );
            assert!(is_held(&bare, &second), "rewritten: {rewritten}");
        }
    }

    /// Somebody else is faster every time. That ends in an error, after which the
    /// row stays where it is and is tried again, and not in a head let go of.
    #[test]
    fn a_head_that_never_stands_still_is_given_up_on() {
        let temp = tempfile::tempdir().unwrap();
        let bare = bare_repository(temp.path());
        let late = commit(&bare, None, "late");
        let mut others = Vec::new();

        let given_up = replace_head_read_by(&bare, PR, None, &late, || {
            let held = held_head_blocking(&bare, PR);
            let other = commit(&bare, None, &format!("other {}", others.len()));
            replace_head_blocking(&bare, PR, None, &other).unwrap();
            others.push(other);
            assert!(others.len() < 100, "it never gives up");
            held
        });

        for other in &others {
            assert!(is_held(&bare, other), "a head was let go of");
        }
        assert!(given_up.is_err());
        assert_eq!(
            held_head_blocking(&bare, PR).unwrap().as_ref(),
            others.last()
        );
    }

    /// The row names a head that git has taken apart. It costs the pull request
    /// that one, and neither the new head nor the one its ref held.
    #[test]
    fn a_broken_old_head_costs_no_other() {
        let temp = tempfile::tempdir().unwrap();
        let bare = bare_repository(temp.path());
        let gone = commit(&bare, None, "gone");
        let broken = commit(&bare, Some(&gone), "broken");
        std::fs::remove_file(bare.join("objects").join(&gone[..2]).join(&gone[2..])).unwrap();
        let held = commit(&bare, None, "held");
        let new = commit(&bare, None, "new");
        replace_head_blocking(&bare, PR, None, &held).unwrap();

        replace_head_blocking(&bare, PR, Some(&broken), &new).unwrap();

        assert_eq!(held_head_blocking(&bare, PR).unwrap(), Some(new));
        assert!(is_held(&bare, &held), "the sound one was let go of as well");
    }

    /// A push follows the branch of a pull request between its row and the ref
    /// that is written for that row.
    #[tokio::test]
    async fn the_first_head_does_not_replace_one_that_was_pushed_since() {
        let temp = tempfile::tempdir().unwrap();
        let bare = bare_repository(temp.path());
        let first = commit(&bare, None, "opened with");
        let pushed = commit(&bare, None, "pushed since");
        let opened = PendingCommit::local(&bare, first.clone()).await.unwrap();
        replace_head_blocking(&bare, PR, None, &pushed).unwrap();

        opened.settle(PR).await;

        assert!(is_held(&bare, &pushed), "the pushed head was let go of");
        assert_eq!(held_head_blocking(&bare, PR).unwrap(), Some(pushed));
        assert!(is_held(&bare, &first));
        let pending = kept_refs::under(&bare, "refs/plombir/pending/").await;
        assert_eq!(pending.unwrap(), []);
    }

    /// The daily pass found no ref for a head, and a push has written one before
    /// the pass does. That costs neither head its ref, nor the commit filed in the
    /// same go.
    #[tokio::test]
    async fn the_daily_pass_does_not_replace_a_head_that_was_pushed_since() {
        let temp = tempfile::tempdir().unwrap();
        let bare = bare_repository(temp.path());
        let recorded = commit(&bare, None, "in the row");
        let reviewed = commit(&bare, None, "reviewed");
        let pushed = commit(&bare, None, "pushed since");
        let named = |sha: &String, role| NamedCommit {
            pr_id: PR,
            number: 1,
            sha: sha.clone(),
            role,
        };
        let missing = [
            (named(&recorded, CommitRole::Head), head_ref(PR)),
            (
                named(&reviewed, CommitRole::Reviewed),
                reviewed_ref(PR, &reviewed),
            ),
        ];
        replace_head_blocking(&bare, PR, None, &pushed).unwrap();

        let mut settled = Settled::default();
        file_missing(&bare, &missing, &mut settled).await;

        assert!(is_held(&bare, &pushed), "the pushed head was let go of");
        assert_eq!(held_head_blocking(&bare, PR).unwrap(), Some(pushed));
        assert!(is_held(&bare, &recorded) && is_held(&bare, &reviewed));
        assert_eq!((settled.held, settled.failed.len()), (2, 0), "{settled:?}");
    }

    /// A comment of an imported pull request names a commit of that pull
    /// request, or none; its head is on a ref before anything is written.
    #[tokio::test]
    async fn an_imported_comment_names_only_commits_of_its_pull_request() {
        let temp = tempfile::tempdir().unwrap();
        let bare = temp.path().join("repo.git");
        git(
            temp.path(),
            &["init", "--bare", "-q", bare.to_str().unwrap()],
        );
        let earlier = commit(&bare, None, "an earlier commit of the pull request");
        let head = commit(&bare, Some(&earlier), "its head");
        let foreign = commit(&bare, None, "another pull request's");
        let missing = "1".repeat(40);
        let named =
            |commits: [&String; 4]| -> HashSet<String> { commits.into_iter().cloned().collect() };

        let commits = ImportedCommits::hold(
            &bare,
            Some(&head),
            None,
            None,
            named([&earlier, &head, &foreign, &missing]),
        )
        .await;

        for own in [&earlier, &head] {
            assert_eq!(commits.own(Some(own.clone())).as_ref(), Some(own));
        }
        for other in [&foreign, &missing, &"main".to_string()] {
            assert_eq!(commits.own(Some(other.clone())), None);
        }
        let refs = kept_refs::under(&bare, "refs/plombir/").await.unwrap();
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].1, head);

        let commits =
            ImportedCommits::hold(&bare, Some(&missing), None, None, named([&earlier; 4])).await;
        assert_eq!(
            commits.own(Some(earlier)),
            None,
            "the source's head never arrived, so nothing is known to be its"
        );
    }

    /// The blocking pool is full, so the ref waits in its queue while the task
    /// that asked for it is aborted. It is still going to be written, and until
    /// then nobody may move or delete the repository.
    #[test]
    fn a_ref_still_to_be_written_keeps_the_lock_of_its_operation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir().unwrap();
            let bare = root.path().join("repo.git");
            git(
                root.path(),
                &["init", "--bare", "-q", bare.to_str().unwrap()],
            );
            let head = commit(&bare, None, "the head");
            let subject = crate::operation_lock::Subject::Repository(5);
            let lock = crate::operation_lock::take(root.path(), subject)
                .await
                .unwrap();

            let (release, wait) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || wait.recv());
            let task = tokio::spawn({
                let bare = bare.clone();
                async move {
                    let held = lock.scope(PendingCommit::local(&bare, head)).await;
                    held.map(PendingCommit::leave)
                }
            });
            tokio::task::yield_now().await;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());

            // Asked without the pool, which has no thread to spare.
            let file =
                std::fs::File::open(root.path().join(".locks").join("repository-5.lock")).unwrap();
            assert!(
                file.try_lock().is_err(),
                "the lock was free with a ref still to come"
            );
            let refs = || git(&bare, &["for-each-ref", "refs/plombir/pending/"]);
            assert_eq!(refs(), "");

            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            // The pool has one thread, so this runs after the ref is written.
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            assert_eq!(refs().lines().count(), 1);
            assert!(file.try_lock().is_ok(), "nobody is left to hold the lock");
        });
    }

    async fn repository_and_author(db: &DatabaseConnection) -> (i64, i64) {
        let owner =
            rg_db::ops::user_ops::create_user(db, "held", "held@example.invalid", "", "held")
                .await
                .unwrap();
        let now = chrono::Utc::now();
        let repository = rg_db::ops::repo_ops::create(
            db,
            rg_db::entities::repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner.id),
                name: Set("held".to_string()),
                description: Set(None),
                is_private: Set(false),
                default_branch: Set("main".to_string()),
                fork_id: Set(None),
                stars_count: Set(0),
                forks_count: Set(0),
                org_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                deleted_at: Set(None),
                origin_repo_id: Set(None),
            },
        )
        .await
        .unwrap();
        (repository.id, owner.id)
    }

    /// The id of a merged pull request that names `head`, `base` and `merge`.
    async fn merged_row(
        db: &DatabaseConnection,
        repo_id: i64,
        author_id: i64,
        number: i64,
        [head, base, merge]: [&String; 3],
    ) -> i64 {
        let now = chrono::Utc::now();
        rg_db::entities::pull_request::ActiveModel {
            head_is_external: Set(false),
            id: NotSet,
            repo_id: Set(repo_id),
            number: Set(number),
            title: Set("imported".to_string()),
            body: Set(None),
            state: Set("merged".to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(author_id),
            reviewer_id: Set(None),
            head_branch: Set(format!("feature-{number}")),
            base_branch: Set("main".to_string()),
            head_sha: Set(Some(head.clone())),
            merge_strategy: Set(None),
            merge_commit_sha: Set(Some(merge.clone())),
            base_sha: Set(Some(base.clone())),
            head_repo_id: Set(None),
            ci_approved_sha: Set(None),
            ci_approved_by: Set(None),
            ci_approved_at: Set(None),
            milestone_id: Set(None),
            labels: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            closed_at: Set(Some(now)),
            merged_at: Set(Some(now)),
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
            closing_issues: sea_orm::NotSet,
        }
        .insert(db)
        .await
        .unwrap()
        .id
    }

    /// What a merged pull request is shown between is on its refs as soon as its
    /// row names it, without waiting for the daily pass. A commit the row does
    /// not name, or the source no longer had, gets none.
    #[tokio::test]
    async fn an_imported_pull_request_keeps_the_commits_its_row_names() {
        let temp = tempfile::tempdir().unwrap();
        let bare = temp.path().join("repo.git");
        git(
            temp.path(),
            &["init", "--bare", "-q", bare.to_str().unwrap()],
        );
        let base = commit(&bare, None, "the base branch");
        let head = commit(&bare, Some(&base), "the head");
        let merge = commit(&bare, Some(&base), "the squash");
        let other = commit(&bare, None, "not what the row says");
        let missing = "1".repeat(40);

        let db = crate::test_support::migrated_memory_database().await;
        let (repo_id, author_id) = repository_and_author(&db).await;
        let mut ids = Vec::new();
        for number in [1, 2] {
            ids.push(merged_row(&db, repo_id, author_id, number, [&head, &base, &merge]).await);
        }

        let first = ImportedCommits::hold(
            &bare,
            Some(&head),
            Some(&base),
            Some(&merge),
            HashSet::new(),
        )
        .await;
        let pending = kept_refs::under(&bare, "refs/plombir/pending/")
            .await
            .unwrap();
        assert_eq!(pending.len(), 3, "{pending:?}");
        first.settle(&db, repo_id, 1).await;
        // Without its head, and with a base the row does not name.
        ImportedCommits::hold(
            &bare,
            Some(&missing),
            Some(&other),
            Some(&merge),
            HashSet::new(),
        )
        .await
        .settle(&db, repo_id, 2)
        .await;
        // No row: the import was refused.
        ImportedCommits::hold(&bare, Some(&head), Some(&base), None, HashSet::new())
            .await
            .settle(&db, repo_id, 3)
            .await;

        let mut kept = kept_refs::under(&bare, "refs/plombir/").await.unwrap();
        kept.sort();
        let mut expected = vec![
            (base_ref(ids[0]), base),
            (head_ref(ids[0]), head),
            (merge_ref(ids[0]), merge.clone()),
            (merge_ref(ids[1]), merge),
        ];
        expected.sort();
        assert_eq!(kept, expected);
    }
}
