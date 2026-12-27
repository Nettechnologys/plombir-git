//! Which branch of this server's repository an imported pull request is opened
//! from (card_e0da85bcaa76).
//!
//! A pull request names its head by a branch, and the source says only what
//! that branch is called. For one opened from a fork the name says nothing
//! here: taken as it stands, it is either no branch at all or, worse, the
//! imported repository's own branch of the same name, whose next push would
//! become the head of somebody else's pull request.
//!
//! So an open pull request whose branch did not come over with the clone gets a
//! branch of its own, `pr-<number>/<branch>`, at the head the source keeps for
//! it. The clone brought that commit under `refs/imported-pulls/`, which stays
//! as it is. An import that finds the repository cloned already brings the heads
//! that are new under a name of the source's own below it ([`KeptHeads`]), so
//! that one source's number 7 never replaces another's (card_e6384d980656).
//!
//! **Whose branch it is** is written down before the branch is made, in the
//! pull request's `imported_objects` row. A branch under such a name with no
//! row behind it is somebody's, at whatever commit it stands: the import takes
//! another name. One with a row was left by an import that stopped before the
//! pull request was written, and the next import goes on with it.
//!
//! A pull request that is over is read from its commits and needs no branch. Its
//! head is recorded as `<owner>:<branch>`, which no branch can be called.

use std::path::Path;

use anyhow::{Context, Result};
use rg_db::ops::imported_object_ops::{self, ObjectKind, SourceRepository};
use rg_db::ops::pull_request_ops;
use rg_git::cli_gateway::global_gateway;
use sea_orm::DatabaseConnection;
use sha2::{Digest, Sha256};

use super::github_client::GitHubPR;
use super::gitlab_client::GitLabMR;
use super::service::{ImportStats, ImportedObjectFailure, IMPORTED_PULL_HEADS_PREFIX};
use super::source_refs;
use crate::operation_lock::OperationLock;
use crate::repo::service::try_get_branch_sha;

/// The longest `pull_requests.head_branch` MySQL holds.
const MAX_HEAD_CHARS: usize = 255;

/// Names tried for a pull request's own branch before giving up.
const NAMES_TRIED: usize = 20;

/// The head of a pull request in the source's words.
pub(super) struct SourceHead {
    /// What the import calls the pull request, for its failure lists.
    pub(super) called: String,
    pub(super) number: i64,
    /// `None` when what the source calls it is no name of a branch.
    pub(super) branch: Option<String>,
    pub(super) sha: Option<String>,
    /// Whose fork the branch is in, or `None` for the imported repository.
    pub(super) fork_of: Option<String>,
    /// The source does not say that the head is the imported repository's own:
    /// it is a fork's, or there is no telling whose. Its code was written
    /// without anybody's leave to run it here.
    pub(super) external: bool,
    pub(super) open: bool,
}

/// For a fork the source does not name the owner of: a deleted one, or any at
/// GitLab, whose merge requests carry only a project number.
const UNNAMED_FORK: &str = "fork";

/// For a branch of the imported repository whose name git could not have.
const UNNAMED_SOURCE: &str = "source";

impl From<&GitHubPR> for SourceHead {
    fn from(pr: &GitHubPR) -> Self {
        // GitHub labels a head `owner:branch`, Gitea with the branch alone.
        let label = pr.head.label.as_deref().unwrap_or_default();
        let (labelled_owner, labelled_branch) = match label.split_once(':') {
            Some((owner, branch)) => (Some(owner), branch),
            None => (None, label),
        };
        let from_fork = match (&pr.head.repo, &pr.base.repo) {
            (Some(head), Some(base)) => head.id != base.id,
            // The fork is deleted.
            (None, Some(_)) => true,
            (_, None) => false,
        };
        // Gitea answers `refs/pull/<n>/head` once the branch is gone.
        let branch = if pr.head.ref_name.starts_with("refs/") && !labelled_branch.is_empty() {
            labelled_branch
        } else {
            &pr.head.ref_name
        };
        Self {
            called: format!("pull request #{}", pr.number),
            number: pr.number,
            branch: source_refs::branch(branch),
            sha: Some(pr.head.sha.clone()),
            fork_of: from_fork.then(|| {
                pr.head
                    .repo
                    .as_ref()
                    .map(|repo| repo.owner.login.as_str())
                    .or(labelled_owner)
                    .filter(|owner| !owner.is_empty())
                    .unwrap_or(UNNAMED_FORK)
                    .to_string()
            }),
            external: from_fork || pr.base.repo.is_none(),
            open: pr.state != "closed" && !pr.is_merged(),
        }
    }
}

impl From<&GitLabMR> for SourceHead {
    fn from(mr: &GitLabMR) -> Self {
        // No source project is a fork that was deleted.
        let from_fork = mr.source_project_id != Some(mr.target_project_id);
        Self {
            called: format!("merge request !{}", mr.iid),
            number: mr.iid,
            branch: source_refs::branch(&mr.source_branch),
            sha: mr.sha.clone(),
            fork_of: from_fork.then(|| UNNAMED_FORK.to_string()),
            external: from_fork,
            open: !matches!(mr.state.as_str(), "closed" | "merged") && mr.merged_at.is_none(),
        }
    }
}

impl SourceHead {
    /// The head of a pull request that has no branch here, in a form that is
    /// not a branch name.
    fn elsewhere(&self) -> String {
        let head = match (&self.fork_of, &self.branch) {
            (None, Some(branch)) => branch.clone(),
            (Some(owner), Some(branch)) => format!("{owner}:{branch}"),
            (Some(_), None) => format!("{UNNAMED_FORK}:pr-{}", self.number),
            (None, None) => format!("{UNNAMED_SOURCE}:pr-{}", self.number),
        };
        if head.chars().count() > MAX_HEAD_CHARS {
            return format!("{UNNAMED_FORK}:pr-{}", self.number);
        }
        head
    }

    /// The name to try `attempt`th, from 1, for a branch of its own.
    fn own_name(&self, attempt: usize) -> String {
        let prefix = match attempt {
            1 => format!("pr-{}", self.number),
            _ => format!("pr-{}-{attempt}", self.number),
        };
        self.branch
            .as_ref()
            .map(|branch| format!("{prefix}/{branch}"))
            .filter(|branch| {
                let refname = format!("refs/heads/{branch}");
                rg_git::refname::validate_refname(&refname).is_ok()
                    && rg_git::refname::check_new_refname_length(&refname).is_ok()
            })
            .unwrap_or_else(|| format!("{prefix}/head"))
    }
}

/// Where the head of a pull request is here, before its row is written.
pub(super) struct PlacedHead {
    /// What `head_branch` is to say.
    pub(super) branch: String,
    /// What `head_sha` is to say.
    pub(super) sha: Option<String>,
    /// Open at the source, and its commit is not here: there is nothing to
    /// diff or merge, so it is imported as closed.
    pub(super) lost: bool,
    source: SourceHead,
    /// The branch is one the import made for this pull request alone.
    own: bool,
}

/// Where the heads of the source being imported are, and what this import did
/// to bring them.
///
/// The clone keeps them by number alone. Those fetched later are kept under
/// [`Heads::name_of_source`]. Either were put there by this import or left by an
/// earlier one; the latter may have moved at the source since, so of them only
/// the ones the source still names are taken.
#[derive(Debug, Default)]
pub(super) struct KeptHeads {
    /// This import made the clone, so all that is kept by number is this
    /// source's, and current.
    pub(super) cloned: bool,
    /// This import fetched the ones kept under the source's name.
    pub(super) fetched: bool,
    /// The source did not give its heads, or none of those that were missing,
    /// and is not asked again.
    pub(super) refused: bool,
    /// The bytes the repository held before this import wrote to it, once known.
    pub(super) held_before: Option<u64>,
    /// The bytes of LFS objects that the fetched heads point at.
    pub(super) lfs_bytes: u64,
}

impl KeptHeads {
    /// What the clone step of an import with `stats` left.
    pub(super) fn after_clone(stats: &ImportStats) -> Self {
        Self {
            cloned: stats.repo_cloned,
            refused: stats.pull_request_heads_failed.is_some(),
            held_before: stats.repo_cloned.then_some(0),
            ..Self::default()
        }
    }
}

/// The repository the heads of one import are placed in.
pub(super) struct Heads<'a> {
    pub(super) db: &'a DatabaseConnection,
    pub(super) repo_path: &'a Path,
    /// The import's right to write there, which a branch being made or deleted
    /// keeps when the import is cancelled.
    pub(super) turn: &'a OperationLock,
    pub(super) source: SourceRepository<'a>,
    pub(super) kept: KeptHeads,
}

impl Heads<'_> {
    /// What the heads of the source are kept under when the clone did not bring
    /// them: a name no number can be, and no other source has.
    pub(super) fn name_of_source(&self) -> String {
        let named = format!("{}\n{}", self.source.origin, self.source.source_repo_id);
        format!("by-{}", &hex::encode(Sha256::digest(named))[..16])
    }

    /// Those of `new` the source should be asked for, because they are not here
    /// as it names them. For a pull request that is over it is asked once: the
    /// commits of an old one may be gone there too.
    pub(super) async fn lacking<'h>(&self, new: &'h [SourceHead]) -> Result<Vec<&'h SourceHead>> {
        let mut lacking = Vec::new();
        if self.kept.refused {
            return Ok(lacking);
        }
        let asked_before = self.kept.cloned || self.kept.fetched;
        for head in new.iter().filter(|head| head.open || !asked_before) {
            if head.sha.is_some() && self.kept_head(head).await? != head.sha {
                lacking.push(head);
            }
        }
        Ok(lacking)
    }

    /// Take note of a fetch that was made for `lacking`. Every fetch asks for
    /// all the heads of the source, so one that brought none of these says that
    /// it does not have them, and the next page of its list would ask again.
    pub(super) async fn fetched_for(&mut self, lacking: &[&SourceHead]) -> Result<()> {
        self.kept.fetched = true;
        for head in lacking {
            if self.kept_head(head).await? == head.sha {
                return Ok(());
            }
        }
        self.kept.refused = true;
        Ok(())
    }

    /// Decide where `head` is here, and create the branch it needs.
    pub(super) async fn place(&self, head: SourceHead) -> Result<PlacedHead> {
        let mut placed = PlacedHead {
            branch: head.elsewhere(),
            sha: head.sha.clone(),
            lost: false,
            source: head,
            own: false,
        };
        if !placed.source.open {
            return Ok(placed);
        }
        let kept = self.kept_head(&placed.source).await?;
        if placed.source.fork_of.is_none() {
            // The repository's own branch, as the clone brought it. One that is
            // missing with nothing to restore it from is what it was at the
            // source.
            if let Some(branch) = &placed.source.branch {
                let has_it = match &kept {
                    None => true,
                    Some(sha) => match self.tip(branch).await? {
                        None => false,
                        Some(_) if self.kept.cloned && !self.kept.fetched => true,
                        // Cloned by an earlier import, it may be behind the
                        // source since, or be somebody else's of the same name.
                        Some(tip) => {
                            tip == *sha
                                || rg_git::kept_refs::is_ancestor(self.repo_path, sha, &tip).await?
                        }
                    },
                };
                if has_it {
                    return Ok(placed);
                }
            }
        }
        match kept {
            None => placed.lost = true,
            Some(sha) => {
                let (branch, sha) = self.own_branch(&placed.source, sha).await?;
                placed.branch = branch;
                placed.sha = Some(sha);
                placed.own = true;
            }
        }
        Ok(placed)
    }

    /// Say what became of `placed` once its row was `written`, or was not
    /// because the number is somebody else's here: then the branch made for it
    /// goes too.
    pub(super) async fn settle(
        &self,
        placed: PlacedHead,
        written: bool,
        stats: &mut ImportStats,
    ) -> Result<()> {
        if written {
            if placed.source.open && placed.source.fork_of.is_some() {
                *stats.inventory.fork_heads.get_or_insert(0) += 1;
            }
            if placed.lost {
                stats.prs_without_head.push(ImportedObjectFailure {
                    source: placed.source.called,
                    reason: "its commit did not come with the repository, so there is nothing \
                             to merge and it is closed here",
                });
            }
            return Ok(());
        }
        let (true, Some(sha)) = (placed.own, placed.sha) else {
            return Ok(());
        };
        // A branch that a pull request is open from is that pull request's,
        // whoever made it.
        if !pull_request_ops::names_head_branch(self.db, self.source.repo_id, &placed.branch)
            .await?
        {
            if let Err(error) = self.change_own_branch(&placed.branch, &sha, false).await {
                // Moved since: what is on it now is not the import's to delete.
                tracing::warn!(
                    branch = %placed.branch,
                    error = %format!("{error:#}"),
                    "the branch made for a pull request that was not imported stays"
                );
            }
        }
        let number = placed.source.number.to_string();
        imported_object_ops::forget_unwritten(self.db, &self.source, &number).await
    }

    /// A branch that is this pull request's alone, and the commit it is at.
    async fn own_branch(&self, head: &SourceHead, sha: String) -> Result<(String, String)> {
        let number = head.number.to_string();
        let left =
            imported_object_ops::find(self.db, &self.source, ObjectKind::PullRequest, &number)
                .await?
                .filter(|record| record.local_id.is_none());
        if let Some((branch, at)) = left.and_then(|record| record.branch.zip(record.branch_sha)) {
            // At another commit it was pushed to since, or was never made and
            // somebody took the name: either way it is not the import's now.
            if self.tip(&branch).await?.as_deref() == Some(at.as_str())
                && !self.is_a_head(&branch).await?
            {
                return Ok((branch, at));
            }
            // So that its name can be tried again if there is no such branch.
            imported_object_ops::forget_unwritten(self.db, &self.source, &number).await?;
        }
        let mut refused = None;
        for attempt in 1..=NAMES_TRIED {
            let branch = head.own_name(attempt);
            match self.tip(&branch).await {
                Ok(None) => {}
                Ok(Some(_)) => continue,
                Err(error) => {
                    refused = Some(error);
                    continue;
                }
            }
            if self.is_a_head(&branch).await?
                || imported_object_ops::is_claimed_branch(self.db, self.source.repo_id, &branch)
                    .await?
            {
                continue;
            }
            imported_object_ops::intend_branch(self.db, &self.source, &number, &branch, &sha)
                .await?;
            // Refused as well when the source has a branch `pr-<number>`, beside
            // which git cannot keep one under that name.
            match self.change_own_branch(&branch, &sha, true).await {
                Ok(()) => return Ok((branch, sha)),
                Err(error) => refused = Some(error),
            }
        }
        imported_object_ops::forget_unwritten(self.db, &self.source, &number).await?;
        let error = refused.unwrap_or_else(|| anyhow::anyhow!("every name for it is taken"));
        Err(error.context(format!(
            "failed to create a branch for the head of {}",
            head.called
        )))
    }

    async fn is_a_head(&self, branch: &str) -> Result<bool> {
        pull_request_ops::names_head_branch(self.db, self.source.repo_id, branch).await
    }

    /// The commit `branch` is at, or `None` without such a branch.
    async fn tip(&self, branch: &str) -> Result<Option<String>> {
        let (repo_path, branch) = (self.repo_path.to_path_buf(), branch.to_owned());
        crate::blocking::run_blocking_git("reading a branch of an import", move || {
            if !repo_path.exists() {
                return Ok(None);
            }
            try_get_branch_sha(&repo_path, &branch)
        })
        .await
    }

    /// Create `branch` at `sha`, unless there is one, or delete it while it is
    /// still at `sha`.
    async fn change_own_branch(&self, branch: &str, sha: &str, create: bool) -> Result<()> {
        let repo_path = self.repo_path.to_path_buf();
        let (refname, sha) = (format!("refs/heads/{branch}"), sha.to_owned());
        let change =
            crate::blocking::change_repository("changing a branch of an import", move || {
                let git = global_gateway()
                    .as_ref()
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                let git = rg_git::invocation::local(git);
                let output = if create {
                    let absent = "0".repeat(sha.len());
                    git.run(&["update-ref", &refname, &sha, &absent], Some(&repo_path))?
                } else {
                    git.run(&["update-ref", "-d", &refname, &sha], Some(&repo_path))?
                };
                output
                    .ensure_success()
                    .with_context(|| format!("git update-ref {refname}"))
                    .map(|_| ())
            });
        self.turn.scope(change).await
    }

    /// The head that is kept here for this pull request.
    ///
    /// One this import brought is taken as the source's even where the API names
    /// another commit: a push between the two. Any other may be an older one or,
    /// among those a clone left, another source's, so there the two have to
    /// agree.
    async fn kept_head(&self, head: &SourceHead) -> Result<Option<String>> {
        let named = |sha: &String| head.sha.as_ref() == Some(sha);
        let by_number = format!("{}/head", head.number);
        let by_source = format!("{}/{by_number}", self.name_of_source());
        let kept = self.kept_ref(&by_source).await?;
        if let Some(sha) = kept.filter(|sha| self.kept.fetched || named(sha)) {
            return Ok(Some(sha));
        }
        let kept = self.kept_ref(&by_number).await?;
        Ok(kept.filter(|sha| self.kept.cloned || named(sha)))
    }

    /// The commit the ref `name` below [`IMPORTED_PULL_HEADS_PREFIX`] is at.
    async fn kept_ref(&self, name: &str) -> Result<Option<String>> {
        let repo_path = self.repo_path.to_path_buf();
        let refname = format!("{IMPORTED_PULL_HEADS_PREFIX}{name}");
        crate::blocking::run_blocking_git("reading an imported head", move || {
            if !repo_path.exists() {
                return Ok(None);
            }
            let repo = rg_git::repository::open(&repo_path)
                .with_context(|| format!("failed to open {}", repo_path.display()))?;
            let Some(mut reference) = repo
                .try_find_reference(refname.as_str())
                .with_context(|| format!("failed to look up {refname}"))?
            else {
                return Ok(None);
            };
            let sha = reference
                .peel_to_id()
                .with_context(|| format!("failed to resolve {refname}"))?
                .to_string();
            Ok(Some(sha))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::ConnectionTrait as _;

    const ANOTHER_COMMIT: &str = "9999999999999999999999999999999999999999";

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = global_gateway()
            .as_ref()
            .unwrap()
            .run(args, Some(repo))
            .unwrap();
        output.ensure_success().unwrap();
        output.stdout_str().trim().to_string()
    }

    /// A bare repository with a commit on `main` and a second one kept as the
    /// head of pull request 7; the two commits.
    fn repository() -> (tempfile::TempDir, String, String) {
        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "-q", "--bare", "-b", "main"]);
        let tree = git(directory.path(), &["write-tree"]);
        let commit = |message: &str| {
            git(
                directory.path(),
                &[
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit-tree",
                    &tree,
                    "-m",
                    message,
                ],
            )
        };
        let (main, head) = (commit("main"), commit("head"));
        git(directory.path(), &["update-ref", "refs/heads/main", &main]);
        git(
            directory.path(),
            &["update-ref", "refs/imported-pulls/7/head", &head],
        );
        (directory, main, head)
    }

    /// The rows a branch belongs to: repository 1 and its owner.
    async fn database() -> DatabaseConnection {
        let db = crate::test_support::migrated_memory_database().await;
        for statement in [
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) \
             VALUES(1, 'importer', 'importer@example.invalid', 'x', 0, 1, '2024-01-01', '2024-01-01')",
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) \
             VALUES(1, 1, 'imported', 0, 'main', 0, 0, '2024-01-01', '2024-01-01')",
        ] {
            db.execute_unprepared(statement).await.unwrap();
        }
        db
    }

    async fn turn(root: &Path) -> OperationLock {
        let subject = crate::operation_lock::Subject::Repository(1);
        crate::operation_lock::take(root, subject).await.unwrap()
    }

    fn heads<'a>(
        db: &'a DatabaseConnection,
        repo_path: &'a Path,
        turn: &'a OperationLock,
        cloned: bool,
    ) -> Heads<'a> {
        Heads {
            db,
            repo_path,
            turn,
            source: SourceRepository {
                repo_id: 1,
                origin: "github",
                source_repo_id: 11,
            },
            kept: KeptHeads {
                cloned,
                ..KeptHeads::default()
            },
        }
    }

    fn from_fork(branch: &str, sha: &str) -> SourceHead {
        SourceHead {
            called: "pull request #7".to_string(),
            number: 7,
            branch: source_refs::branch(branch),
            sha: Some(sha.to_string()),
            fork_of: Some("mallory".to_string()),
            external: true,
            open: true,
        }
    }

    fn tip(repo: &Path, branch: &str) -> Option<String> {
        try_get_branch_sha(repo, branch).unwrap()
    }

    #[tokio::test]
    async fn a_taken_name_is_passed_over_and_an_unwritten_row_leaves_no_branch() {
        let (directory, main, head) = repository();
        let repo = directory.path();
        let db = database().await;
        let turn = turn(directory.path()).await;
        let heads = heads(&db, repo, &turn, true);
        // `pr-7` is a branch, so nothing can be kept below it. `pr-7-2/feature`
        // is somebody's, and standing at the very commit does not make it ours.
        git(repo, &["update-ref", "refs/heads/pr-7", &main]);
        git(repo, &["update-ref", "refs/heads/pr-7-2/feature", &head]);
        git(repo, &["pack-refs", "--all"]);

        let placed = heads.place(from_fork("feature", &head)).await.unwrap();
        assert_eq!(placed.branch, "pr-7-3/feature");
        assert_eq!(tip(repo, &placed.branch), Some(head.clone()));

        // Left by an import that stopped here, it is found again: the row says
        // whose it is. Not written, it goes, and the row with it.
        let again = heads.place(from_fork("feature", &head)).await.unwrap();
        assert_eq!(again.branch, placed.branch);
        let mut stats = ImportStats::default();
        heads.settle(again, false, &mut stats).await.unwrap();
        assert_eq!(tip(repo, "pr-7-3/feature"), None);
        assert_eq!(tip(repo, "pr-7-2/feature"), Some(head));
        assert!(
            !imported_object_ops::is_claimed_branch(&db, 1, "pr-7-3/feature")
                .await
                .unwrap()
        );
        assert!(stats.inventory.fork_heads.is_none());
    }

    /// The branch an interrupted import left was pushed to since: it is not the
    /// import's to give to the pull request any more.
    #[tokio::test]
    async fn a_branch_that_moved_since_is_left_to_whoever_moved_it() {
        let (directory, main, head) = repository();
        let repo = directory.path();
        let db = database().await;
        let turn = turn(directory.path()).await;
        let heads = heads(&db, repo, &turn, true);
        heads.place(from_fork("feature", &head)).await.unwrap();
        git(repo, &["update-ref", "refs/heads/pr-7/feature", &main]);

        let placed = heads.place(from_fork("feature", &head)).await.unwrap();
        assert_eq!(placed.branch, "pr-7-2/feature");
        heads
            .settle(placed, false, &mut ImportStats::default())
            .await
            .unwrap();
        assert_eq!(tip(repo, "pr-7/feature"), Some(main));
        assert_eq!(tip(repo, "pr-7-2/feature"), None);
    }

    #[tokio::test]
    async fn a_branch_a_saved_pull_request_names_is_not_deleted() {
        let (directory, _, head) = repository();
        let repo = directory.path();
        let db = database().await;
        let turn = turn(directory.path()).await;
        let heads = heads(&db, repo, &turn, true);
        let placed = heads.place(from_fork("feature", &head)).await.unwrap();
        db.execute_unprepared(
            "INSERT INTO pull_requests(repo_id, number, title, state, author_id, head_branch, base_branch, created_at, updated_at) \
             VALUES(1, 7, 'saved', 'open', 1, 'pr-7/feature', 'main', '2024-01-01', '2024-01-01')",
        )
        .await
        .unwrap();
        heads
            .settle(placed, false, &mut ImportStats::default())
            .await
            .unwrap();
        assert_eq!(tip(repo, "pr-7/feature"), Some(head));
    }

    #[tokio::test]
    async fn a_name_git_does_not_take_does_not_stop_the_import() {
        let (directory, _, head) = repository();
        let too_long = "b".repeat(300);
        for branch in ["a..b", too_long.as_str()] {
            let db = database().await;
            let turn = turn(directory.path()).await;
            let heads = heads(&db, directory.path(), &turn, true);
            let placed = heads.place(from_fork(branch, &head)).await.unwrap();
            assert_eq!(placed.branch, "pr-7/head");
            heads
                .settle(placed, false, &mut ImportStats::default())
                .await
                .unwrap();
        }
        let db = database().await;
        let turn = turn(directory.path()).await;
        let mut over = from_fork(&too_long, &head);
        over.open = false;
        let placed = heads(&db, directory.path(), &turn, true)
            .place(over)
            .await
            .unwrap();
        assert_eq!(placed.branch, "fork:pr-7");
    }

    /// Kept heads are numbered by their source. Without a clone of this one,
    /// number 7 may be another repository's.
    #[tokio::test]
    async fn a_head_kept_for_another_source_is_not_taken() {
        let (directory, _, head) = repository();
        let db = database().await;
        let turn = turn(directory.path()).await;
        let named_otherwise = || from_fork("feature", ANOTHER_COMMIT);
        let placed = heads(&db, directory.path(), &turn, false)
            .place(named_otherwise())
            .await
            .unwrap();
        assert!(placed.lost);
        assert_eq!(placed.branch, "mallory:feature");

        // A push between the clone and the listing: what was cloned stands.
        let placed = heads(&db, directory.path(), &turn, true)
            .place(named_otherwise())
            .await
            .unwrap();
        assert!(!placed.lost);
        assert_eq!(placed.sha, Some(head));
    }

    #[tokio::test]
    async fn a_branch_of_the_repository_itself_keeps_its_name() {
        let (directory, main, head) = repository();
        let db = database().await;
        let turn = turn(directory.path()).await;
        let heads = heads(&db, directory.path(), &turn, true);
        let own = |branch: &str| SourceHead {
            fork_of: None,
            external: false,
            ..from_fork(branch, &head)
        };
        let placed = heads.place(own("main")).await.unwrap();
        assert_eq!(placed.branch, "main");
        assert_eq!(tip(directory.path(), "main"), Some(main));

        // Gitea keeps a pull request open without its branch.
        let placed = heads.place(own("gone")).await.unwrap();
        assert_eq!(placed.branch, "pr-7/gone");
        assert_eq!(placed.sha, Some(head.clone()));
    }

    /// The heads fetched since the clone are kept by their source. This import's
    /// are taken as they are; an earlier import's only while the source still
    /// names them. The branch of the pull request's name is its head only if it
    /// has the commit.
    #[tokio::test]
    async fn heads_that_came_after_the_clone_are_taken_from_their_source() {
        let (directory, main, head) = repository();
        let repo = directory.path();
        let db = database().await;
        let turn = turn(directory.path()).await;
        let mut heads = heads(&db, repo, &turn, false);
        let name = heads.name_of_source();
        heads.source.source_repo_id += 1;
        assert_ne!(name, heads.name_of_source());
        heads.source.source_repo_id -= 1;
        let later = git(
            repo,
            &[
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                &format!("{main}^{{tree}}"),
                "-p",
                &main,
                "-m",
                "later",
            ],
        );
        let kept_as = format!("refs/imported-pulls/{name}/7/head");
        git(repo, &["update-ref", &kept_as, &later]);

        let mut stats = ImportStats::default();
        for (fetched, named, expected) in [
            (true, ANOTHER_COMMIT, Some(&later)),
            (false, ANOTHER_COMMIT, None),
            (false, later.as_str(), Some(&later)),
            // Not fetched since, and an earlier import's clone has it.
            (false, head.as_str(), Some(&head)),
        ] {
            heads.kept.fetched = fetched;
            let new = from_fork("feature", named);
            assert_eq!(
                !heads.lacking(&[new]).await.unwrap().is_empty(),
                named == ANOTHER_COMMIT
            );
            let placed = heads.place(from_fork("feature", named)).await.unwrap();
            assert_eq!(placed.lost, expected.is_none(), "{fetched} {named}");
            if expected.is_some() {
                assert_eq!(placed.sha.as_ref(), expected, "{fetched} {named}");
            }
            heads.settle(placed, false, &mut stats).await.unwrap();
        }

        let own = || SourceHead {
            fork_of: None,
            external: false,
            ..from_fork("main", &later)
        };
        let placed = heads.place(own()).await.unwrap();
        assert_eq!(placed.branch, "pr-7/main");
        heads.settle(placed, false, &mut stats).await.unwrap();
        git(repo, &["update-ref", "refs/heads/main", &later]);
        assert_eq!(heads.place(own()).await.unwrap().branch, "main");

        // What is over is asked for once, and a source that refused never.
        let over = || SourceHead {
            open: false,
            ..from_fork("feature", ANOTHER_COMMIT)
        };
        heads.kept.fetched = false;
        assert_eq!(heads.lacking(&[over()]).await.unwrap().len(), 1);
        heads.kept.fetched = true;
        assert!(heads.lacking(&[over()]).await.unwrap().is_empty());
        heads.kept.refused = true;
        let new = [from_fork("feature", ANOTHER_COMMIT)];
        assert!(heads.lacking(&new).await.unwrap().is_empty());
    }

    /// Whose code a head is has to be said by the source. Silence is not "ours".
    #[test]
    fn a_head_nobody_vouches_for_is_from_outside() {
        let pull_request = |head: serde_json::Value, base: serde_json::Value| -> GitHubPR {
            serde_json::from_value(serde_json::json!({
                "number": 7, "title": "a change", "body": null, "state": "open", "draft": false,
                "user": null, "labels": [], "milestone": null,
                "created_at": "2024-01-01T00:00:00Z", "updated_at": "2024-01-01T00:00:00Z",
                "closed_at": null,
                "head": {"label": null, "ref": "feature", "sha": ANOTHER_COMMIT, "repo": head},
                "base": {"label": null, "ref": "main", "sha": ANOTHER_COMMIT, "repo": base}
            }))
            .unwrap()
        };
        let repo = |id: i64| {
            serde_json::json!({
                "id": id, "name": "widgets", "full_name": "team/widgets", "description": null,
                "private": false, "default_branch": "main", "html_url": "", "clone_url": "",
                "owner": {"id": 1, "login": "team"}
            })
        };
        let null = || serde_json::Value::Null;
        for (head, base, external) in [
            (repo(1), repo(1), false),
            (repo(2), repo(1), true),
            (null(), repo(1), true),
            (repo(1), null(), true),
            (null(), null(), true),
        ] {
            let pr = pull_request(head, base);
            assert_eq!(SourceHead::from(&pr).external, external, "{pr:?}");
        }
    }
}
