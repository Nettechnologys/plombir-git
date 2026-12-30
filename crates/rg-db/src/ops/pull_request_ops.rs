//! Database operations for pull requests.

use anyhow::{Context, Result};
use sea_orm::sea_query::{Expr, Func, SimpleExpr};
use sea_orm::*;

use crate::entities::pull_request::{self, ActiveModel, Entity as PrEntity, Model as PullRequest};
use crate::entities::{issue, repository};
use crate::exact;
use crate::namespace_locks::RepositoryTransaction;

/// Find a PR by database ID.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<PullRequest>> {
    PrEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find PR by id")
}

/// Find pull requests by IDs (batch query using IN clause).
/// Returns only existing pull requests — missing IDs are silently skipped.
pub async fn find_by_ids(db: &DatabaseConnection, ids: &[i64]) -> Result<Vec<PullRequest>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    PrEntity::find()
        .filter(pull_request::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .context("db: find PRs by ids")
}

/// Read one PR while holding its ownership row for a state handoff.
///
/// PostgreSQL and MySQL render this as `SELECT .. FOR UPDATE`. SQLite omits the
/// clause: a caller that reads before its first write must retry the whole
/// transaction on `SQLITE_BUSY_SNAPSHOT`; a caller that writes first already
/// owns SQLite's database-wide writer slot.
pub async fn lock_by_id_for_update(
    transaction: &DatabaseTransaction,
    id: i64,
) -> Result<Option<PullRequest>> {
    PrEntity::find_by_id(id)
        .lock_exclusive()
        .one(transaction)
        .await
        .context("db: lock PR for ownership handoff")
}

/// Find a PR by (repo_id, number).
pub async fn find_by_repo_and_number(
    db: &impl ConnectionTrait,
    repo_id: i64,
    number: i64,
) -> Result<Option<PullRequest>> {
    PrEntity::find()
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .filter(pull_request::Column::Number.eq(number))
        .one(db)
        .await
        .context("db: find PR by repo and number")
}

/// The numbers every pull request of a repository is filed under — what an import
/// receipt compares with the numbers its source listed.
pub async fn numbers_in_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<i64>> {
    PrEntity::find()
        .select_only()
        .column(pull_request::Column::Number)
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .into_tuple()
        .all(db)
        .await
        .context("db: list pull request numbers of a repository")
}

/// Paginated list of PRs for a repo. Returns (data, total).
///
/// Ordered by `created_at` **and** `id`. Imported pull requests carry the
/// upstream timestamp at second precision, so equal keys are ordinary rather
/// than exotic, and a page cut out of an order the database is free to change
/// between requests repeats one PR and hides another.
pub async fn list_by_repo_paginated(
    db: &DatabaseConnection,
    repo_id: i64,
    state: Option<&str>,
    milestone_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<PullRequest>, i64)> {
    let query = page_query(repo_id, state, milestone_id);

    let total = query
        .clone()
        .count(db)
        .await
        .context("db: count PRs by repo")? as i64;
    let prs = query
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list PRs by repo (paginated)")?;

    Ok((prs, total))
}

/// The ordered selection [`list_by_repo_paginated`] cuts a page from, kept
/// apart so `query_plan_tests` explains the statement the server sends.
pub(crate) fn page_query(
    repo_id: i64,
    state: Option<&str>,
    milestone_id: Option<i64>,
) -> Select<PrEntity> {
    let mut base = PrEntity::find().filter(pull_request::Column::RepoId.eq(repo_id));
    if let Some(s) = state {
        base = base.filter(pull_request::Column::State.eq(s));
    }
    if let Some(milestone_id) = milestone_id {
        base = base.filter(pull_request::Column::MilestoneId.eq(milestone_id));
    }
    base.order_by_desc(pull_request::Column::CreatedAt)
        .order_by_desc(pull_request::Column::Id)
}

/// Get the next PR number for a repo: one past the larger of the highest live
/// number and the highest number a deletion retired (or 1 if neither).
///
/// The answer stops being true the moment anyone else inserts: this read and
/// the write that uses it are separate statements, and `(repo_id, number)` is
/// UNIQUE (`idx_pr_repo_number`). A caller that inserts under this number must
/// therefore treat a backend-confirmed UNIQUE violation as "someone took it,
/// re-read and take the next one" rather than as a failed create — see
/// `rg_core::pull_request::service::insert_with_repo_number`.
///
/// Generic over the connection so the read can be made inside the same
/// transaction as the insert it feeds.
pub async fn next_number<C>(db: &C, repo_id: i64) -> Result<i64>
where
    C: ConnectionTrait,
{
    let max = PrEntity::find()
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .order_by_desc(pull_request::Column::Number)
        .one(db)
        .await
        .context("db: get max PR number")?;
    // A deleted number stays spent: the floor is the highest one a deletion
    // retired, which the live rows no longer show.
    let retired = crate::ops::repo_number_floor_ops::retired_up_to(
        db,
        repo_id,
        crate::ops::repo_number_floor_ops::NumberSpace::PullRequest,
    )
    .await?;
    Ok(Ord::max(max.map_or(0, |m| m.number), retired) + 1)
}

/// Create a new PR.
pub async fn create(db: &impl ConnectionTrait, model: ActiveModel) -> Result<PullRequest> {
    model.insert(db).await.context("db: create PR")
}

/// Whether a pull request of `repo_id`, open or not, has the branch
/// `head_branch` of that repository as its head.
pub async fn names_head_branch(
    db: &DatabaseConnection,
    repo_id: i64,
    head_branch: &str,
) -> Result<bool> {
    let named = with_head_branch(db.get_database_backend(), repo_id, head_branch)
        .count(db)
        .await
        .context("db: look up the pull requests of a branch")?;
    Ok(named > 0)
}

/// Whether a pull request of `repo_id`, open or not, has its branch
/// `head_branch` as its head and says that it was written on another server.
pub async fn has_external_with_head(
    db: &DatabaseConnection,
    repo_id: i64,
    head_branch: &str,
) -> Result<bool> {
    let external = with_head_branch(db.get_database_backend(), repo_id, head_branch)
        .filter(pull_request::Column::HeadIsExternal.eq(true))
        .count(db)
        .await
        .context("db: look up the external pull requests of a branch")?;
    Ok(external > 0)
}

/// The pull requests of `repo_id`, open or not, whose head is its branch
/// `head_branch` and whose CI somebody approved for the commit `head_sha`.
pub async fn list_ci_approved_with_head(
    db: &DatabaseConnection,
    repo_id: i64,
    head_branch: &str,
    head_sha: &str,
) -> Result<Vec<PullRequest>> {
    with_head_branch(db.get_database_backend(), repo_id, head_branch)
        .filter(pull_request::Column::CiApprovedSha.eq(head_sha))
        .all(db)
        .await
        .context("db: list the approved pull requests of a branch")
}

/// The pull requests of `repo_id` whose head is its own branch `head_branch`.
pub(super) fn with_head_branch(
    backend: DbBackend,
    repo_id: i64,
    head_branch: &str,
) -> Select<PrEntity> {
    PrEntity::find()
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .filter(exact::eq(
            backend,
            pull_request::Column::HeadBranch,
            head_branch,
        ))
        .filter(pull_request::Column::HeadRepoId.is_null())
}

/// Update a PR.
pub async fn update(db: &DatabaseConnection, model: ActiveModel) -> Result<PullRequest> {
    model.update(db).await.context("db: update PR")
}

/// Write what is `Set` in `changes` to a pull request, and nothing else of it:
/// the row may have changed since the caller read it. With `state`, only while
/// the pull request is in it. Returns whether it was written.
pub async fn change(
    db: &impl ConnectionTrait,
    pr_id: i64,
    state: Option<&str>,
    changes: ActiveModel,
) -> Result<bool> {
    let mut query = PrEntity::update_many()
        .set(changes)
        .filter(pull_request::Column::Id.eq(pr_id));
    if let Some(state) = state {
        query = query.filter(pull_request::Column::State.eq(state));
    }
    let result = query.exec(db).await.context("db: change PR")?;
    Ok(result.rows_affected == 1)
}

/// Update a PR as one step of a wider database transaction.
pub async fn update_in_transaction(
    transaction: &DatabaseTransaction,
    model: ActiveModel,
) -> Result<PullRequest> {
    model
        .update(transaction)
        .await
        .context("db: update PR in ownership handoff")
}

/// Switch auto-merge off for `pr_id` when it is on; `true` when this call did.
///
/// An attempt that is under way leaves the flag up, so this reaches it too: it
/// is not made again once this has been written.
///
/// Conditional on that state, so two writers that both decide to disarm the
/// same pull request record one `auto_merge_disabled` between them.
pub async fn disarm_auto_merge(db: &impl ConnectionTrait, pr_id: i64) -> Result<bool> {
    let result = PrEntity::update_many()
        .col_expr(pull_request::Column::AutoMergeEnabled, Expr::value(false))
        .col_expr(
            pull_request::Column::AutoMergeStrategy,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            pull_request::Column::AutoMergeEnabledById,
            Expr::value(Option::<i64>::None),
        )
        .col_expr(
            pull_request::Column::AutoMergeEnabledAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .col_expr(
            pull_request::Column::UpdatedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(pull_request::Column::Id.eq(pr_id))
        .filter(pull_request::Column::AutoMergeEnabled.eq(true))
        .exec(db)
        .await
        .context("db: disarm auto-merge")?;
    Ok(result.rows_affected > 0)
}

/// Relinquish auto-merge ownership inside a merge-queue handoff.
///
/// The caller locks and validates the current row before this write. On SQLite
/// that read-to-write upgrade can lose to a concurrent handoff; the enclosing
/// operation retries the whole transaction against a fresh snapshot.
pub async fn disable_auto_merge_for_queue(
    transaction: &DatabaseTransaction,
    pr_id: i64,
) -> Result<bool> {
    let result = PrEntity::update_many()
        .col_expr(pull_request::Column::AutoMergeEnabled, Expr::value(false))
        .col_expr(
            pull_request::Column::AutoMergeStrategy,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            pull_request::Column::AutoMergeEnabledById,
            Expr::value(Option::<i64>::None),
        )
        .col_expr(
            pull_request::Column::AutoMergeEnabledAt,
            Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
        )
        .col_expr(
            pull_request::Column::UpdatedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(pull_request::Column::Id.eq(pr_id))
        .filter(pull_request::Column::AutoMergeEnabled.eq(true))
        .exec(transaction)
        .await
        .context("db: relinquish auto-merge ownership to merge queue")?;
    match result.rows_affected {
        0 => Ok(false),
        1 => Ok(true),
        rows => {
            anyhow::bail!("db: auto-merge ownership handoff affected {rows} PR rows for PR {pr_id}")
        }
    }
}

/// Pull requests whose head is in `source_repo_id`: a fork's, or its own, which
/// name no head repository.
///
/// Not written as `repo_id = X AND head_repo_id IS NULL OR head_repo_id = X`:
/// MySQL makes one range of the two conditions on `head_repo_id` and reads every
/// row where it is `NULL`, nearly all the server has (card_58b3937f1af0). This way
/// each column is looked up in its own index.
fn head_repository_condition(source_repo_id: i64) -> Condition {
    use pull_request::Column::{HeadRepoId, RepoId};
    let head = Func::coalesce([
        Expr::col((PrEntity, HeadRepoId)),
        Expr::col((PrEntity, RepoId)),
    ]);
    Condition::all()
        .add(head_or_base_repository_condition(source_repo_id))
        .add(Expr::expr(head).eq(source_repo_id))
}

/// Pull requests a pipeline or a status of `repo_id` speaks for: the ones whose
/// head lives in it, and the ones it is the base of — a fork's pull request is
/// tested in the repository it targets.
pub(crate) fn head_or_base_repository_condition(repo_id: i64) -> Condition {
    Condition::any()
        .add(pull_request::Column::RepoId.eq(repo_id))
        .add(pull_request::Column::HeadRepoId.eq(repo_id))
}

/// What a pull request names a commit as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitRole {
    Head,
    Base,
    Merge,
    /// Reviewed, commented on, or made by applying a suggestion.
    Reviewed,
}

/// A commit one pull request of a repository names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedCommit {
    pub pr_id: i64,
    pub number: i64,
    pub role: CommitRole,
    pub sha: String,
}

/// Every commit the pull requests of a repository name: their heads, what a
/// merged one is diffed from, and the ones reviews and review comments were
/// written about. As the rows spell them, repeats included.
pub async fn commits_named_in_repo(
    db: &DatabaseConnection,
    repo_id: i64,
) -> Result<Vec<NamedCommit>> {
    use crate::entities::{pr_review, review_comment};

    type PrRow = (i64, i64, Option<String>, Option<String>, Option<String>);
    let rows: Vec<PrRow> = PrEntity::find()
        .select_only()
        .column(pull_request::Column::Id)
        .column(pull_request::Column::Number)
        .column(pull_request::Column::HeadSha)
        .column(pull_request::Column::BaseSha)
        .column(pull_request::Column::MergeCommitSha)
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .order_by_asc(pull_request::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: list the commits pull requests name")?;
    let numbers: std::collections::HashMap<i64, i64> =
        rows.iter().map(|row| (row.0, row.1)).collect();
    let mut named = Vec::new();
    for (pr_id, number, head, base, merge) in rows {
        for (role, sha) in [
            (CommitRole::Head, head),
            (CommitRole::Base, base),
            (CommitRole::Merge, merge),
        ] {
            named.extend(sha.map(|sha| NamedCommit {
                pr_id,
                number,
                role,
                sha,
            }));
        }
    }

    let reviewed: Vec<(i64, String)> = pr_review::Entity::find()
        .select_only()
        .column(pr_review::Column::PrId)
        .column(pr_review::Column::CommitId)
        .distinct()
        .filter(pr_review::Column::RepoId.eq(repo_id))
        .filter(pr_review::Column::CommitId.is_not_null())
        .into_tuple()
        .all(db)
        .await
        .context("db: list the commits reviews name")?;
    let in_repo = || {
        sea_orm::sea_query::Query::select()
            .column(pull_request::Column::Id)
            .from(PrEntity)
            .and_where(pull_request::Column::RepoId.eq(repo_id))
            .to_owned()
    };
    let mut commented = Vec::new();
    for column in [
        review_comment::Column::CommitId,
        review_comment::Column::SuggestionCommitSha,
    ] {
        let shas: Vec<(i64, String)> = review_comment::Entity::find()
            .select_only()
            .column(review_comment::Column::PrId)
            .column(column)
            .distinct()
            .filter(review_comment::Column::PrId.in_subquery(in_repo()))
            .filter(column.is_not_null())
            .into_tuple()
            .all(db)
            .await
            .context("db: list the commits review comments name")?;
        commented.extend(shas);
    }
    for (pr_id, sha) in reviewed.into_iter().chain(commented) {
        // A pull request opened since the first query is the next caller's.
        let Some(&number) = numbers.get(&pr_id) else {
            continue;
        };
        named.push(NamedCommit {
            pr_id,
            number,
            role: CommitRole::Reviewed,
            sha,
        });
    }
    Ok(named)
}

/// Open PRs whose head is the named branch of this source repository.
pub async fn list_open_with_head(
    db: &DatabaseConnection,
    source_repo_id: i64,
    head_branch: &str,
) -> Result<Vec<PullRequest>> {
    open_with_head_query(db.get_database_backend(), source_repo_id, head_branch)
        .all(db)
        .await
        .context("db: find PRs for source branch")
}

/// The open pull requests of `repo_id` that were opened or changed since `since`.
pub async fn list_open_changed_since(
    db: &DatabaseConnection,
    repo_id: i64,
    since: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<PullRequest>> {
    PrEntity::find()
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .filter(pull_request::Column::State.eq("open"))
        .filter(pull_request::Column::UpdatedAt.gte(since))
        .all(db)
        .await
        .context("db: find the pull requests changed since a time")
}

/// [`list_open_with_head`] for the ones that are being merged. A merge that does not
/// take place leaves them open.
pub async fn list_merging_with_head(
    db: &DatabaseConnection,
    source_repo_id: i64,
    head_branch: &str,
) -> Result<Vec<PullRequest>> {
    with_head_query(
        db.get_database_backend(),
        source_repo_id,
        head_branch,
        "merging",
    )
    .all(db)
    .await
    .context("db: find the PRs being merged for a source branch")
}

/// Open PRs whose head is one of the named branches of this source repository.
pub async fn list_open_with_heads(
    db: &DatabaseConnection,
    source_repo_id: i64,
    head_branches: &[String],
) -> Result<Vec<PullRequest>> {
    let mut open = Vec::new();
    for names in head_branches.chunks(COMMITS_PER_QUERY) {
        open.extend(
            PrEntity::find()
                .filter(head_repository_condition(source_repo_id))
                .filter(exact::is_in(
                    db.get_database_backend(),
                    pull_request::Column::HeadBranch,
                    names,
                ))
                .filter(pull_request::Column::State.eq("open"))
                .all(db)
                .await
                .context("db: find PRs for source branches")?,
        );
    }
    Ok(open)
}

pub(crate) fn open_with_head_query(
    backend: DbBackend,
    source_repo_id: i64,
    head_branch: &str,
) -> Select<PrEntity> {
    with_head_query(backend, source_repo_id, head_branch, "open")
}

fn with_head_query(
    backend: DbBackend,
    source_repo_id: i64,
    head_branch: &str,
    state: &str,
) -> Select<PrEntity> {
    PrEntity::find()
        .filter(head_repository_condition(source_repo_id))
        .filter(exact::eq(
            backend,
            pull_request::Column::HeadBranch,
            head_branch,
        ))
        .filter(pull_request::Column::State.eq(state))
}

/// Open PRs whose head is a branch of this source repository whose name starts
/// with `branch_prefix`.
pub async fn list_open_with_head_under(
    db: &DatabaseConnection,
    source_repo_id: i64,
    branch_prefix: &str,
) -> Result<Vec<PullRequest>> {
    let open = PrEntity::find()
        .filter(head_repository_condition(source_repo_id))
        .filter(exact::may_start_with(
            pull_request::Column::HeadBranch,
            branch_prefix,
        ))
        .filter(pull_request::Column::State.eq("open"))
        .all(db)
        .await
        .context("db: find PRs for source branches under a prefix")?;
    // `LIKE` reads a `_` or `%` of the prefix as a wildcard; the rows it
    // matched that way are not under the prefix.
    Ok(open
        .into_iter()
        .filter(|pr| pr.head_branch.starts_with(branch_prefix))
        .collect())
}

/// Commits, or branches, asked about in one statement. SQLite binds at most 32766 values.
const COMMITS_PER_QUERY: usize = 1000;

/// The merged pull requests of `repo_id` whose merge left their base branch at
/// one of `commits`.
pub async fn list_merged_as(
    db: &DatabaseConnection,
    repo_id: i64,
    commits: &[String],
) -> Result<Vec<PullRequest>> {
    let mut merged = Vec::new();
    for commits in commits.chunks(COMMITS_PER_QUERY) {
        merged.extend(
            PrEntity::find()
                .filter(pull_request::Column::RepoId.eq(repo_id))
                .filter(pull_request::Column::State.eq("merged"))
                .filter(pull_request::Column::MergeCommitSha.is_in(commits))
                .all(db)
                .await
                .context("db: list the pull requests merged as commits")?,
        );
    }
    Ok(merged)
}

/// Result of reconciling the open PRs for one source branch.
#[derive(Debug)]
pub struct OpenHeadShaRefresh {
    /// The current open PR rows after every attempted write.
    pub open_prs: Vec<PullRequest>,
    /// Rows whose snapshot changed before its conditional update could land.
    ///
    /// This is not a database failure: another writer won the compare-and-swap.
    /// It is still observable so the caller can re-read its authoritative ref
    /// and retry instead of reporting a silently stale refresh as successful.
    pub stale_rows: u64,
    /// Pull requests left at the head they had because the new one could not be
    /// put on a ref that keeps it. Not among `open_prs`.
    pub unheld: std::collections::HashSet<i64>,
    /// The rows this very call moved. A row somebody else moved in the meantime
    /// is not among them, although it is at the same head. Each with the head it was
    /// moved away from.
    pub moved: std::collections::HashMap<i64, Option<String>>,
}

/// The head SHA, timestamp, and auto-merge state change committed by a
/// conditional open-PR head update.
///
/// Returned directly from the write so callers can emit `pull_request.synchronize`
/// and update their in-memory snapshot without re-reading the row after COMMIT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadMove {
    pub head_sha: Option<String>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// `true` when this head move also disarmed `auto_merge` in the same
    /// transaction ([`move_open_head_without_consent`]).
    pub auto_merge_disarmed: bool,
}

/// Replace one open PR head only while it still has the observed value.
///
/// Returning `None` makes a lost compare-and-swap a first-class outcome. The
/// caller can re-read its authoritative branch ref instead of overwriting the
/// concurrent winner or disguising the race as a database error.
///
/// The merge queue forgets with it that it failed on the old head. The consent to
/// merge stays: it is for the caller to know that it covers the new head too, and
/// to take [`move_open_head_without_consent`] where it does not.
pub async fn compare_and_swap_open_head_sha(
    db: &DatabaseConnection,
    pr_id: i64,
    expected_head: Option<&str>,
    head_sha: Option<&str>,
) -> Result<Option<HeadMove>> {
    let transaction = db.begin().await.context("db: begin a PR head move")?;
    let moved = swap_open_head(&transaction, pr_id, expected_head, head_sha).await?;
    transaction
        .commit()
        .await
        .context("db: commit a PR head move")?;
    Ok(moved)
}

/// The consent to merge that went together with the head it was given for.
#[derive(Debug)]
pub struct WithdrawnConsent {
    /// The head SHA and timestamp committed by the head move.
    pub moved: HeadMove,
    /// Auto-merge was on.
    pub auto_merge: bool,
    /// The attempt that was waiting in the merge queue. What was built for it is
    /// the caller's to clean up.
    pub queue_entry: Option<crate::entities::merge_queue_entry::Model>,
}

/// [`compare_and_swap_open_head_sha`] for a head that nobody agreed to merge:
/// auto-merge goes off and a waiting queue entry is canceled in the transaction
/// that moves the head, so no reader finds the old consent beside the new head,
/// and a consent that cannot be withdrawn leaves the head where it was. An entry
/// whose merge is under way is canceled with `reason` if that merge does not take
/// place ([`super::merge_queue_ops::release`]).
///
/// `None` is a lost compare-and-swap.
pub async fn move_open_head_without_consent(
    db: &DatabaseConnection,
    pr_id: i64,
    expected_head: Option<&str>,
    head_sha: Option<&str>,
    reason: &str,
) -> Result<Option<WithdrawnConsent>> {
    let transaction = db.begin().await.context("db: begin a PR head move")?;
    let Some(mut moved) = swap_open_head(&transaction, pr_id, expected_head, head_sha).await?
    else {
        return Ok(None);
    };
    let auto_merge = disarm_auto_merge(&transaction, pr_id).await?;
    moved.auto_merge_disarmed = auto_merge;
    let withdrawn = WithdrawnConsent {
        moved,
        auto_merge,
        queue_entry: super::merge_queue_ops::withdraw_in_transaction(&transaction, pr_id, reason)
            .await?,
    };
    transaction
        .commit()
        .await
        .context("db: commit a PR head move")?;
    Ok(Some(withdrawn))
}

async fn swap_open_head(
    transaction: &DatabaseTransaction,
    pr_id: i64,
    expected_head: Option<&str>,
    head_sha: Option<&str>,
) -> Result<Option<HeadMove>> {
    let updated_at = chrono::Utc::now();
    let expected_head = match expected_head {
        Some(expected) => pull_request::Column::HeadSha.eq(expected),
        None => pull_request::Column::HeadSha.is_null(),
    };
    let result = PrEntity::update_many()
        .col_expr(
            pull_request::Column::HeadSha,
            Expr::value(head_sha.map(str::to_string)),
        )
        .col_expr(pull_request::Column::UpdatedAt, Expr::value(updated_at))
        .filter(pull_request::Column::Id.eq(pr_id))
        .filter(pull_request::Column::State.eq("open"))
        .filter(expected_head)
        .exec(transaction)
        .await
        .context("db: compare-and-swap PR head SHA")?;
    let moved = result.rows_affected == 1;
    if moved {
        // What the merge queue could not do with the old head says nothing about
        // the new one.
        super::merge_queue_ops::forget_failures_of_old_head(transaction, pr_id).await?;
        Ok(Some(HeadMove {
            head_sha: head_sha.map(str::to_string),
            updated_at,
            auto_merge_disarmed: false,
        }))
    } else {
        Ok(None)
    }
}

/// Refresh open PR head SHAs after a branch move, including fork PRs whose
/// source repository is the moved repository.
///
/// Each row is updated only while `head_sha` still equals the value selected
/// above. A delayed hook must not turn its stale model into an unconditional
/// `UPDATE` after a newer hook has already published a later commit.
#[cfg(test)]
async fn update_open_head_sha(
    db: &DatabaseConnection,
    source_repo_id: i64,
    head_branch: &str,
    head_sha: Option<&str>,
) -> Result<OpenHeadShaRefresh> {
    update_open_head_sha_after_read(db, source_repo_id, head_branch, head_sha, || async {
        Ok(())
    })
    .await
}

#[cfg(test)]
async fn update_open_head_sha_after_read<F, Fut>(
    db: &DatabaseConnection,
    source_repo_id: i64,
    head_branch: &str,
    head_sha: Option<&str>,
    after_read: F,
) -> Result<OpenHeadShaRefresh>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let prs = open_with_head_query(db.get_database_backend(), source_repo_id, head_branch)
        .all(db)
        .await
        .context("db: find PRs for pushed branch")?;

    // Test seam for a deterministic stale-snapshot interleaving. Production's
    // callback is a no-op; keeping the pause here avoids timing-based race tests.
    after_read().await?;

    let mut stale_rows = 0;
    let mut moved = std::collections::HashMap::new();
    for pr in prs {
        if pr.head_sha.as_deref() == head_sha {
            continue;
        }

        if compare_and_swap_open_head_sha(db, pr.id, pr.head_sha.as_deref(), head_sha)
            .await?
            .is_some()
        {
            moved.insert(pr.id, pr.head_sha);
        } else {
            stale_rows += 1;
        }
    }

    // Return a fresh snapshot for pull_request CI. In particular, a writer
    // that lost its CAS must hand the caller the winner's SHA, never the stale
    // model it selected before the race.
    let open_prs = open_with_head_query(db.get_database_backend(), source_repo_id, head_branch)
        .all(db)
        .await
        .context("db: reload PRs after head SHA refresh")?;

    Ok(OpenHeadShaRefresh {
        open_prs,
        stale_rows,
        unheld: Default::default(),
        moved,
    })
}

/// The states in which a pull request still needs its two branches.
const UNFINISHED: [&str; 2] = ["open", "merging"];

/// How many open pull requests go into `base_branch` of `repo_id`. Without the
/// branch none of them can be shown or merged, so it must not be deleted on
/// another PR's merge either.
pub async fn count_open_with_base(
    db: &DatabaseConnection,
    repo_id: i64,
    base_branch: &str,
) -> Result<u64> {
    PrEntity::find()
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .filter(exact::eq(
            db.get_database_backend(),
            pull_request::Column::BaseBranch,
            base_branch,
        ))
        .filter(pull_request::Column::State.is_in(UNFINISHED))
        .count(db)
        .await
        .context("db: count open PRs into a base branch")
}

/// How many open pull requests take `head_branch` of `source_repo_id` as
/// their head — fork PRs included. A branch some open PR still reads must not
/// be deleted on another PR's merge.
pub async fn count_open_with_head(
    db: &DatabaseConnection,
    source_repo_id: i64,
    head_branch: &str,
) -> Result<u64> {
    PrEntity::find()
        .filter(head_repository_condition(source_repo_id))
        .filter(exact::eq(
            db.get_database_backend(),
            pull_request::Column::HeadBranch,
            head_branch,
        ))
        .filter(pull_request::Column::State.is_in(UNFINISHED))
        .count(db)
        .await
        .context("db: count open PRs on a head branch")
}

/// Enabled auto-merge PRs that news about a commit of `repo_id` may release,
/// see [`head_or_base_repository_condition`].
pub async fn list_auto_merge_for_head_commit(
    db: &DatabaseConnection,
    repo_id: i64,
    commit_sha: &str,
) -> Result<Vec<PullRequest>> {
    PrEntity::find()
        .filter(head_or_base_repository_condition(repo_id))
        .filter(pull_request::Column::HeadSha.eq(commit_sha))
        .filter(pull_request::Column::State.eq("open"))
        .filter(pull_request::Column::AutoMergeEnabled.eq(true))
        .all(db)
        .await
        .context("db: list auto-merge PRs for head commit")
}

/// Every pull request of the instance whose auto-merge is on and may take place,
/// as `(id, updated_at)`.
pub async fn list_waiting_auto_merges(
    db: &DatabaseConnection,
) -> Result<Vec<(i64, chrono::DateTime<chrono::Utc>)>> {
    PrEntity::find()
        .select_only()
        .columns([pull_request::Column::Id, pull_request::Column::UpdatedAt])
        .filter(pull_request::Column::State.eq("open"))
        .filter(pull_request::Column::AutoMergeEnabled.eq(true))
        .filter(pull_request::Column::IsDraft.eq(false))
        .order_by_asc(pull_request::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: list the pull requests that wait for auto-merge")
}

/// Open pull requests whose head is `commit_sha` and that `repo_id` speaks for,
/// see [`head_or_base_repository_condition`].
pub async fn list_open_for_head_commit(
    db: &DatabaseConnection,
    repo_id: i64,
    commit_sha: &str,
) -> Result<Vec<PullRequest>> {
    PrEntity::find()
        .filter(head_or_base_repository_condition(repo_id))
        .filter(pull_request::Column::HeadSha.eq(commit_sha))
        .filter(pull_request::Column::State.eq("open"))
        .order_by_asc(pull_request::Column::Id)
        .all(db)
        .await
        .context("db: list open PRs for head commit")
}

/// Whether the auto-merge read as `attempt` is still on and may take place: not
/// called off since, not enabled by somebody else, not merged.
///
/// The flag stays up while an attempt is made. Two attempts are kept apart by
/// the lock of the merge, and one that a dying server left is made again.
pub async fn auto_merge_stands(db: &DatabaseConnection, attempt: &PullRequest) -> Result<bool> {
    let standing = PrEntity::find()
        .filter(auto_merge_attempt(attempt))
        .filter(pull_request::Column::State.eq("open"))
        .count(db)
        .await
        .context("db: look whether an auto-merge still stands")?;
    Ok(standing > 0)
}

/// Disarm a rejected enable request without touching different authority.
pub async fn clear_auto_merge_attempt(
    db: &DatabaseConnection,
    attempt: &PullRequest,
) -> Result<bool> {
    let by = attempt.auto_merge_enabled_by_id;
    disarm_auto_merge_attempt(db, attempt, by, "enable_failed").await
}

/// Disarm a request nobody stands behind any more: whoever made it is disabled
/// or gone. Different authority is not touched.
pub async fn call_off_auto_merge(db: &DatabaseConnection, attempt: &PullRequest) -> Result<bool> {
    disarm_auto_merge_attempt(db, attempt, None, "account_disabled").await
}

/// `by` and `reason` are what the timeline says about it.
async fn disarm_auto_merge_attempt(
    db: &DatabaseConnection,
    attempt: &PullRequest,
    by: Option<i64>,
    reason: &str,
) -> Result<bool> {
    let named = by.as_slice();
    crate::contention::retry_transaction("call off an auto-merge", || async move {
        let transaction = RepositoryTransaction::begin(db, attempt.repo_id, named).await?;
        let changed = PrEntity::update_many()
            .col_expr(pull_request::Column::AutoMergeEnabled, Expr::value(false))
            .col_expr(
                pull_request::Column::AutoMergeStrategy,
                Expr::value(Option::<String>::None),
            )
            .col_expr(
                pull_request::Column::AutoMergeEnabledById,
                Expr::value(Option::<i64>::None),
            )
            .col_expr(
                pull_request::Column::AutoMergeEnabledAt,
                Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
            )
            .col_expr(
                pull_request::Column::UpdatedAt,
                Expr::value(chrono::Utc::now()),
            )
            .filter(auto_merge_attempt(attempt))
            .exec(&*transaction)
            .await
            .context("db: clear failed auto-merge attempt")?
            .rows_affected
            > 0;
        if changed {
            super::pr_event_ops::record_in(
                &transaction,
                attempt.id,
                by,
                "auto_merge_disabled",
                None,
                serde_json::json!({"reason": reason}),
            )
            .await?;
        }
        transaction.commit("failed auto-merge cleanup").await?;
        Ok(changed)
    })
    .await
}

fn auto_merge_attempt(attempt: &PullRequest) -> Condition {
    // These fields are read back from the database after enable, so timestamp
    // precision is already normalized for the backend. This is an authority
    // identity, NOT a unique generation: MySQL may store whole seconds. Same
    // actor/strategy requests within that precision may match; cleanup can
    // disarm an equivalent re-enable. Every merge independently checks current
    // head approval and pins it.
    let (Some(actor), Some(strategy), Some(enabled_at)) = (
        attempt.auto_merge_enabled_by_id,
        attempt.auto_merge_strategy.as_deref(),
        attempt.auto_merge_enabled_at,
    ) else {
        return Condition::all().add(Expr::val(1).eq(0));
    };
    Condition::all()
        .add(pull_request::Column::Id.eq(attempt.id))
        .add(pull_request::Column::AutoMergeEnabled.eq(true))
        .add(pull_request::Column::AutoMergeEnabledById.eq(actor))
        .add(pull_request::Column::AutoMergeStrategy.eq(strategy))
        .add(pull_request::Column::AutoMergeEnabledAt.eq(enabled_at))
}

/// Atomically move an open PR into the short-lived `merging` state.
///
/// `strategy` is written with the claim: whoever finishes the merge of a
/// process that died has nothing else to learn it from.
///
/// For an auto-merge, `attempt` is the row it was read from, and the claim holds
/// only while it stands ([`auto_merge_stands`]): much is read between that
/// question and this write, and whoever calls it off meanwhile has called it off.
///
/// The issues the merge closes are written down with the claim too, when the pull
/// request goes into the default branch: `named` finds in its description the
/// numbers it wants closed. A change of the description or of the default branch
/// after this changes nothing.
pub async fn claim_merge(
    db: &DatabaseConnection,
    pr_id: i64,
    strategy: &str,
    attempt: Option<&PullRequest>,
    named: fn(&str) -> Vec<i64>,
) -> Result<bool> {
    crate::contention::retry_transaction("claim a merge", || async move {
        let transaction = db.begin().await.context("db: begin the claim of a merge")?;
        let result = PrEntity::update_many()
            .col_expr(pull_request::Column::State, Expr::value("merging"))
            .col_expr(pull_request::Column::MergeStrategy, Expr::value(strategy))
            .col_expr(pull_request::Column::ClosingIssues, no_issues())
            .col_expr(
                pull_request::Column::UpdatedAt,
                Expr::value(chrono::Utc::now()),
            )
            .filter(pull_request::Column::Id.eq(pr_id))
            .filter(attempt.map_or_else(Condition::all, auto_merge_attempt))
            .filter(pull_request::Column::State.eq("open"))
            .exec(&transaction)
            .await
            .context("db: claim PR merge")?;
        if result.rows_affected != 1 {
            transaction
                .rollback()
                .await
                .context("db: roll back the claim of a merge")?;
            return Ok(false);
        }
        // Read now that the row is held: nobody edits the description between
        // this and the claim.
        let closing = issues_to_close(&transaction, pr_id, named).await?;
        if !closing.is_empty() {
            write_down_issues(&transaction, pr_id, &closing).await?;
        }
        transaction
            .commit()
            .await
            .context("db: commit the claim of a merge")?;
        Ok(true)
    })
    .await
}

/// What [`pull_request::Model::closing_issues`] is when there is nothing to close.
pub(crate) fn no_issues() -> SimpleExpr {
    Expr::value(Option::<String>::None)
}

/// Make `numbers` the issues that the merge of `pr_id` has still to close.
async fn write_down_issues(db: &impl ConnectionTrait, pr_id: i64, numbers: &[i64]) -> Result<()> {
    let written = if numbers.is_empty() {
        None
    } else {
        Some(serde_json::to_string(numbers).context("db: encode issue numbers")?)
    };
    PrEntity::update_many()
        .col_expr(pull_request::Column::ClosingIssues, Expr::value(written))
        .filter(pull_request::Column::Id.eq(pr_id))
        .exec(db)
        .await
        .context("db: write down the issues a merge closes")?;
    Ok(())
}

/// The numbers in a [`pull_request::Model::closing_issues`].
pub(crate) fn issues_written_down(closing: &str) -> Result<Vec<i64>> {
    serde_json::from_str(closing).context("db: decode the issues a merge closes")
}

/// Issue `number` of `repo_id` was opened again: no merge that has begun closes
/// it any more. In the transaction that opens the issue and after it is written,
/// which is the order a merge ends in too ([`super::merge_completion_ops`]).
pub(crate) async fn keep_issue_open(
    db: &impl ConnectionTrait,
    repo_id: i64,
    number: i64,
) -> Result<()> {
    let merges: Vec<i64> = PrEntity::find()
        .select_only()
        .column(pull_request::Column::Id)
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .filter(pull_request::Column::ClosingIssues.is_not_null())
        .order_by_asc(pull_request::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: find the merges with issues to close")?;
    for pr_id in merges {
        let closing: Option<Option<String>> = PrEntity::find_by_id(pr_id)
            .select_only()
            .column(pull_request::Column::ClosingIssues)
            .lock_exclusive()
            .into_tuple()
            .one(db)
            .await
            .context("db: read the issues a merge closes")?;
        let Some(closing) = closing.flatten() else {
            continue;
        };
        let mut numbers = match issues_written_down(&closing) {
            Ok(numbers) => numbers,
            Err(error) => {
                // A merge that cannot read them closes none of them either.
                tracing::warn!(pr_id, error = %format!("{error:#}"), "unreadable issue numbers");
                continue;
            }
        };
        if numbers.contains(&number) {
            numbers.retain(|other| *other != number);
            write_down_issues(db, pr_id, &numbers).await?;
        }
    }
    Ok(())
}

/// The numbers the merge of `pr_id` closes: those `named` finds in its
/// description that are open issues of the repository by now, if it goes into the
/// default branch. An issue filed later under such a number is not meant, and nor
/// is one that is closed and that somebody opens before the merge has ended.
async fn issues_to_close(
    transaction: &DatabaseTransaction,
    pr_id: i64,
    named: fn(&str) -> Vec<i64>,
) -> Result<Vec<i64>> {
    let Some(pr) = PrEntity::find_by_id(pr_id)
        .one(transaction)
        .await
        .context("db: read a claimed PR")?
    else {
        return Ok(Vec::new());
    };
    let numbers = named(pr.body.as_deref().unwrap_or_default());
    if numbers.is_empty() {
        return Ok(numbers);
    }
    let default_branch: Option<String> = repository::Entity::find_by_id(pr.repo_id)
        .select_only()
        .column(repository::Column::DefaultBranch)
        .into_tuple()
        .one(transaction)
        .await
        .context("db: read the default branch a merge goes into")?;
    if default_branch.as_deref() != Some(pr.base_branch.as_str()) {
        return Ok(Vec::new());
    }
    issue::Entity::find()
        .select_only()
        .column(issue::Column::Number)
        .filter(issue::Column::RepoId.eq(pr.repo_id))
        .filter(issue::Column::Number.is_in(numbers))
        .filter(issue::Column::State.eq("open"))
        .order_by_asc(issue::Column::Number)
        .into_tuple()
        .all(transaction)
        .await
        .context("db: find the issues a merge closes")
}

/// Give a claim back: the merge did not take place.
pub async fn restore_merge_claim(db: &DatabaseConnection, pr_id: i64) -> Result<()> {
    PrEntity::update_many()
        .col_expr(pull_request::Column::State, Expr::value("open"))
        .col_expr(
            pull_request::Column::MergeStrategy,
            Expr::value(Option::<String>::None),
        )
        .col_expr(pull_request::Column::ClosingIssues, no_issues())
        .col_expr(
            pull_request::Column::UpdatedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(pull_request::Column::Id.eq(pr_id))
        .filter(pull_request::Column::State.eq("merging"))
        .exec(db)
        .await
        .context("db: restore PR merge claim")?;
    Ok(())
}

/// Pull requests with a merge claimed and not settled, on every repository.
/// Whether somebody is still at work on one, the row does not say.
pub async fn list_merging(db: &DatabaseConnection) -> Result<Vec<PullRequest>> {
    PrEntity::find()
        .filter(pull_request::Column::State.eq("merging"))
        .order_by_asc(pull_request::Column::Id)
        .all(db)
        .await
        .context("db: list claimed PR merges")
}

/// Merged pull requests whose issues could not be closed with them.
pub async fn list_merged_with_issues_to_close(db: &DatabaseConnection) -> Result<Vec<i64>> {
    PrEntity::find()
        .select_only()
        .column(pull_request::Column::Id)
        .filter(pull_request::Column::State.eq("merged"))
        .filter(pull_request::Column::ClosingIssues.is_not_null())
        .order_by_asc(pull_request::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: list merged PRs with issues to close")
}

/// The numbers of the pull requests `ids`, by repository and id.
pub async fn numbers_by_ids(
    db: &DatabaseConnection,
    ids: &[i64],
) -> Result<std::collections::HashMap<(i64, i64), i64>> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let numbers: Vec<(i64, i64, i64)> = PrEntity::find()
        .select_only()
        .column(pull_request::Column::RepoId)
        .column(pull_request::Column::Id)
        .column(pull_request::Column::Number)
        .filter(pull_request::Column::Id.is_in(ids.iter().copied()))
        .into_tuple()
        .all(db)
        .await
        .context("db: find PR numbers by ids")?;
    Ok(numbers
        .into_iter()
        .map(|(repo_id, id, number)| ((repo_id, id), number))
        .collect())
}

/// [`pull_request::Model::was_merged`] by the traces of the merge alone.
fn has_traces_of_a_merge() -> Condition {
    Condition::any()
        .add(pull_request::Column::MergedAt.is_not_null())
        .add(pull_request::Column::MergeCommitSha.ne(""))
}

/// Pull requests that were merged and are `open` or `closed` all the same.
pub async fn list_merged_in_another_state(db: &DatabaseConnection) -> Result<Vec<i64>> {
    PrEntity::find()
        .select_only()
        .column(pull_request::Column::Id)
        .filter(pull_request::Column::State.is_in(["open", "closed"]))
        .filter(has_traces_of_a_merge())
        .order_by_asc(pull_request::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: list merged PRs in another state")
}

/// Make the state of a pull request that was merged say so again. Returns
/// whether it did not. Nobody may be merging it. It closes no issue: it was merged
/// long ago.
pub async fn restore_merged(db: &DatabaseConnection, pr_id: i64) -> Result<bool> {
    let result = PrEntity::update_many()
        .col_expr(pull_request::Column::State, Expr::value("merged"))
        .col_expr(pull_request::Column::AutoMergeEnabled, Expr::value(false))
        .col_expr(pull_request::Column::ClosingIssues, no_issues())
        .filter(pull_request::Column::Id.eq(pr_id))
        .filter(pull_request::Column::State.ne("merged"))
        .filter(has_traces_of_a_merge())
        .exec(db)
        .await
        .context("db: restore the state of a merged PR")?;
    Ok(result.rows_affected == 1)
}

/// The open pull requests opened against one repository.
pub async fn list_open_in_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<PullRequest>> {
    PrEntity::find()
        .filter(pull_request::Column::RepoId.eq(repo_id))
        .filter(pull_request::Column::State.eq("open"))
        .order_by_asc(pull_request::Column::Id)
        .all(db)
        .await
        .context("db: list the open pull requests of a repository")
}

/// Record a maintainer's permission for this PR's CI to run, against the head
/// commit they were looking at.
///
/// Conditional on `head_sha` for the same reason the auto-merge claim above is
/// conditional on `state`: the row can move between the caller reading it and
/// this statement running, and an approval written for a head that has since
/// been replaced is an approval of code nobody reviewed. `false` means the head
/// moved under the approver — the caller re-reads and tells them so, rather than
/// stamping the new commit as approved (card_94834ecee708).
pub async fn approve_ci_for_head(
    db: &DatabaseConnection,
    pr_id: i64,
    head_sha: &str,
    approved_by: i64,
) -> Result<bool> {
    let result = PrEntity::update_many()
        .col_expr(
            pull_request::Column::CiApprovedSha,
            Expr::value(head_sha.to_string()),
        )
        .col_expr(pull_request::Column::CiApprovedBy, Expr::value(approved_by))
        .col_expr(
            pull_request::Column::CiApprovedAt,
            Expr::value(chrono::Utc::now()),
        )
        .filter(pull_request::Column::Id.eq(pr_id))
        .filter(pull_request::Column::State.eq("open"))
        .filter(pull_request::Column::HeadSha.eq(head_sha))
        .exec(db)
        .await
        .context("db: approve pull-request CI")?;
    Ok(result.rows_affected == 1)
}

#[cfg(test)]
mod head_sha_refresh_tests {
    //! card_9d3b68368396: post-push tasks may finish out of order. A refresh
    //! selected before a newer task committed used to retain a stale full model
    //! and overwrite the newer `head_sha` after the newer task returned success.

    use super::*;
    use crate::entities::repository;

    struct TempDb {
        path: std::path::PathBuf,
    }

    impl TempDb {
        fn new(label: &str) -> Self {
            Self {
                path: std::env::temp_dir().join(format!(
                    "plombir-git-pr-head-refresh-{label}-{}.db",
                    uuid::Uuid::new_v4().simple()
                )),
            }
        }

        fn url(&self) -> String {
            format!("sqlite://{}?mode=rwc", self.path.display())
        }
    }

    impl Drop for TempDb {
        #[allow(
            clippy::let_underscore_must_use,
            reason = "cleanup must not mask the assertion that failed the test"
        )]
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
            }
        }
    }

    async fn fixture(label: &str, initial_head: &str) -> (TempDb, DatabaseConnection, i64, i64) {
        let temp = TempDb::new(label);
        let db = crate::connect_with_pool(&temp.url(), crate::TEST_CONNECT_TIMEOUT_SECS, 60, 4)
            .await
            .expect("connect to throwaway database");
        crate::run_migrations(&db).await.expect("run migrations");

        let owner = crate::ops::user_ops::create_user(
            &db,
            label,
            &format!("{label}@example.invalid"),
            "",
            label,
        )
        .await
        .expect("create PR owner");
        let now = chrono::Utc::now();
        let repo = crate::ops::repo_ops::create(
            &db,
            repository::ActiveModel {
                id: NotSet,
                owner_id: Set(owner.id),
                name: Set("repo".to_string()),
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
        .expect("create PR repository");
        let pr = create(
            &db,
            ActiveModel {
                id: NotSet,
                repo_id: Set(repo.id),
                number: Set(1),
                title: Set("racing head".to_string()),
                body: Set(None),
                state: Set("open".to_string()),
                is_draft: Set(false),
                auto_merge_enabled: Set(false),
                auto_merge_strategy: Set(None),
                auto_merge_enabled_by_id: Set(None),
                auto_merge_enabled_at: Set(None),
                author_id: Set(owner.id),
                reviewer_id: Set(None),
                head_branch: Set("feature".to_string()),
                base_branch: Set("main".to_string()),
                head_sha: Set(Some(initial_head.to_string())),
                merge_strategy: Set(None),
                merge_commit_sha: Set(None),
                base_sha: Set(None),
                head_repo_id: Set(None),
                head_is_external: Set(false),
                ci_approved_sha: Set(None),
                ci_approved_by: Set(None),
                ci_approved_at: Set(None),
                milestone_id: Set(None),
                labels: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                closed_at: Set(None),
                merged_at: Set(None),
                original_author: NotSet,
                original_author_id: NotSet,
                original_service: NotSet,
                closing_issues: sea_orm::NotSet,
            },
        )
        .await
        .expect("create open PR");

        (temp, db, repo.id, pr.id)
    }

    async fn stored_head(db: &DatabaseConnection, pr_id: i64) -> String {
        find_by_id(db, pr_id)
            .await
            .expect("read PR")
            .expect("PR still exists")
            .head_sha
            .expect("open PR has a head")
    }

    /// card_4b11c1e21c94: what was decided about an open pull request is not
    /// written to one that has been merged since, and an edit takes back nothing
    /// that somebody else wrote.
    #[tokio::test]
    async fn a_change_is_written_only_in_the_state_it_was_judged_by() {
        let (_temp, db, _repo_id, pr_id) = fixture("change", "head").await;
        let read = |db: DatabaseConnection| async move {
            find_by_id(&db, pr_id).await.unwrap().expect("the PR")
        };
        let titled = |title: &str| ActiveModel {
            title: Set(title.to_string()),
            ..Default::default()
        };
        assert!(claim_merge(&db, pr_id, "merge", None, |_| Vec::new())
            .await
            .unwrap());

        let closed = ActiveModel {
            state: Set("closed".to_string()),
            ..titled("closed")
        };
        assert!(!change(&db, pr_id, Some("open"), closed).await.unwrap());
        let pr = read(db.clone()).await;
        assert_eq!(
            (pr.state.as_str(), pr.title.as_str()),
            ("merging", "racing head")
        );

        assert!(change(&db, pr_id, None, titled("renamed")).await.unwrap());
        let pr = read(db.clone()).await;
        assert_eq!(
            (pr.state.as_str(), pr.title.as_str()),
            ("merging", "renamed")
        );
        assert_eq!(pr.head_sha.as_deref(), Some("head"));
        assert_eq!(pr.merge_strategy.as_deref(), Some("merge"));
    }

    /// card_93ff15a6dea0: either trace of a merge proves it, for an import may know
    /// only one. The base commit is no trace: a pull request closed without a
    /// merge has one too.
    #[tokio::test]
    async fn a_merge_is_known_by_its_traces_and_not_by_the_state_alone() {
        let (_temp, db, repo_id, pr_id) = fixture("traces", "head").await;
        let now = chrono::Utc::now();
        let sha = || Some("2222222222222222222222222222222222222222".to_string());
        let cases = [
            ("open", None, None, false),
            ("closed", None, None, false),
            ("closed", None, Some(String::new()), false),
            ("open", Some(now), None, true),
            ("closed", None, sha(), true),
            ("closed", Some(now), sha(), true),
        ];
        for (state, merged_at, merge_commit_sha, merged) in cases {
            let case = format!("{state} {merged_at:?} {merge_commit_sha:?}");
            let row = ActiveModel {
                state: Set(state.to_string()),
                merged_at: Set(merged_at),
                merge_commit_sha: Set(merge_commit_sha),
                base_sha: Set(sha()),
                auto_merge_enabled: Set(true),
                ..Default::default()
            };
            assert!(change(&db, pr_id, None, row).await.unwrap());
            let before = find_by_id(&db, pr_id).await.unwrap().unwrap();
            assert_eq!(before.was_merged(), merged, "{case}");
            let listed = list_merged_in_another_state(&db).await.unwrap();
            assert_eq!(listed, if merged { vec![pr_id] } else { vec![] }, "{case}");

            assert_eq!(restore_merged(&db, pr_id).await.unwrap(), merged, "{case}");

            let after = find_by_id(&db, pr_id).await.unwrap().unwrap();
            if merged {
                let expected = PullRequest {
                    state: "merged".to_string(),
                    auto_merge_enabled: false,
                    ..before
                };
                assert_eq!(after, expected, "{case}");
                assert!(!restore_merged(&db, pr_id).await.unwrap(), "{case}: twice");
            } else {
                assert_eq!(after, before, "{case}");
            }
        }
        assert!(list_merged_in_another_state(&db).await.unwrap().is_empty());

        // And the deletion looks at them itself.
        assert!(change(
            &db,
            pr_id,
            None,
            ActiveModel {
                state: Set("closed".to_string()),
                ..Default::default()
            }
        )
        .await
        .unwrap());
        assert!(matches!(
            delete_with_dependents(&db, None, repo_id, pr_id)
                .await
                .unwrap(),
            PrDeletion::Refused { .. }
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_newer_head_survives_both_write_orders_and_the_loser_is_visible() {
        const INITIAL: &str = "1111111111111111111111111111111111111111";
        const OLDER: &str = "2222222222222222222222222222222222222222";
        const NEWER: &str = "3333333333333333333333333333333333333333";

        // Ordinary order: the older hook commits, then the newer one advances it.
        let (_temp, db, repo_id, pr_id) = fixture("old-first", INITIAL).await;
        let old = update_open_head_sha(&db, repo_id, "feature", Some(OLDER))
            .await
            .expect("store the older head");
        let new = update_open_head_sha(&db, repo_id, "feature", Some(NEWER))
            .await
            .expect("store the newer head");
        assert_eq!(old.stale_rows, 0);
        assert_eq!(new.stale_rows, 0);
        assert_eq!(stored_head(&db, pr_id).await, NEWER);

        // Overtaken order: the older hook retains INITIAL in memory, the newer
        // hook commits NEWER, and only then is the stale writer released.
        let (_temp, db, repo_id, pr_id) = fixture("new-first", INITIAL).await;
        let older_selected = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_older = std::sync::Arc::new(tokio::sync::Notify::new());
        let selected = older_selected.clone();
        let release = release_older.clone();
        let stale_writer = update_open_head_sha_after_read(
            &db,
            repo_id,
            "feature",
            Some(OLDER),
            move || async move {
                selected.notify_one();
                release.notified().await;
                Ok(())
            },
        );
        let winning_writer = async {
            older_selected.notified().await;
            let result = update_open_head_sha(&db, repo_id, "feature", Some(NEWER)).await;
            release_older.notify_one();
            result
        };

        let (stale, winner) = tokio::join!(stale_writer, winning_writer);
        let winner = winner.expect("the newer writer succeeds");
        let stale = stale.expect("a lost CAS is an outcome, not a database failure");
        assert_eq!(winner.stale_rows, 0);
        assert_eq!(
            stale.stale_rows, 1,
            "the overtaken writer must report its lost compare-and-swap"
        );
        assert_eq!(stored_head(&db, pr_id).await, NEWER);
        assert_eq!(
            stale.open_prs[0].head_sha.as_deref(),
            Some(NEWER),
            "the loser must return the winner's fresh row for pull_request CI"
        );
    }
}

/// What [`delete_with_dependents`] found when it held the row.
#[derive(Clone, Debug, PartialEq)]
pub enum PrDeletion {
    /// The pull request and its dependents are gone. What is left of its
    /// attachments are the files under these keys of the blob storage, and of
    /// `queued`, the entry it was waiting in the merge queue with, what was built
    /// for that attempt.
    Deleted {
        blob_keys: Vec<String>,
        queued: Option<Box<crate::entities::merge_queue_entry::Model>>,
    },
    /// No such pull request — already deleted.
    Gone,
    /// The pull request is being merged or was merged: its commits are, or are
    /// about to be, in its base branch, and it stays as their record.
    Refused { state: String },
    /// The merge queue has taken it for a merge, which nothing calls back.
    AlreadyMerging,
}

/// Delete an `open` or `closed` pull request and every row that hangs off it —
/// review comments, reviews, reviewer requests, attachments, timeline events,
/// its merge-queue entry — in one transaction, after retiring its number so it
/// is never handed out again.
///
/// The state is re-read under the row lock, inside the transaction that
/// deletes: a merge that claimed the pull request after the caller looked at
/// it must win, not lose its record.
///
/// The children are deleted explicitly rather than left to foreign keys: not
/// every one of these tables was created with a cascading key, and a
/// half-deleted pull request would leave reviews and events pointing at an id
/// nothing will ever show again. The files of the attachments are the caller's
/// to delete, and only now: no transaction brings them back.
///
/// `by` is who asks, an administrator of its repository `repo_id`, see
/// [`super::administration_ops::begin_in_repository`].
pub async fn delete_with_dependents(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    pr_id: i64,
) -> Result<PrDeletion> {
    use crate::entities::{
        attachment, merge_queue_entry, pr_event, pr_label, pr_review, pr_reviewer_request,
        review_comment,
    };

    crate::contention::retry_transaction("delete pull request", || async move {
        let txn = super::administration_ops::begin_in_repository(db, repo_id, by).await?;
        let pr = lock_by_id_for_update(&txn, pr_id).await?;
        let Some(pr) = pr.filter(|pr| pr.repo_id == repo_id) else {
            return Ok(PrDeletion::Gone);
        };
        if pr.was_merged() || (pr.state != "open" && pr.state != "closed") {
            return Ok(PrDeletion::Refused { state: pr.state });
        }
        // Held as well: nobody takes it for a merge from here on.
        let entry = merge_queue_entry::Entity::find()
            .filter(merge_queue_entry::Column::PrId.eq(pr_id))
            .lock_exclusive()
            .one(&txn)
            .await
            .context("db: lock the merge queue entry of a PR")?;
        if entry
            .as_ref()
            .is_some_and(|entry| entry.status == "running")
        {
            return Ok(PrDeletion::AlreadyMerging);
        }
        let queued = entry.filter(|entry| entry.status == "queued").map(Box::new);
        crate::ops::repo_number_floor_ops::retire(
            &txn,
            pr.repo_id,
            crate::ops::repo_number_floor_ops::NumberSpace::PullRequest,
            pr.number,
        )
        .await?;
        // Held, so that nobody attaches anything to them any more.
        let comments: Vec<i64> = review_comment::Entity::find()
            .select_only()
            .column(review_comment::Column::Id)
            .filter(review_comment::Column::PrId.eq(pr_id))
            .lock_exclusive()
            .into_tuple()
            .all(&txn)
            .await
            .context("db: lock PR review comments")?;
        let blob_keys = crate::ops::attachment_ops::delete_all(
            &txn,
            &[
                (attachment::Column::PullRequestId, &[pr_id]),
                (attachment::Column::ReviewCommentId, &comments),
            ],
        )
        .await?;
        review_comment::Entity::delete_many()
            .filter(review_comment::Column::PrId.eq(pr_id))
            .exec(&txn)
            .await
            .context("db: delete PR review comments")?;
        pr_review::Entity::delete_many()
            .filter(pr_review::Column::PrId.eq(pr_id))
            .exec(&txn)
            .await
            .context("db: delete PR reviews")?;
        pr_reviewer_request::Entity::delete_many()
            .filter(pr_reviewer_request::Column::PrId.eq(pr_id))
            .exec(&txn)
            .await
            .context("db: delete PR reviewer requests")?;
        pr_event::Entity::delete_many()
            .filter(pr_event::Column::PrId.eq(pr_id))
            .exec(&txn)
            .await
            .context("db: delete PR events")?;
        pr_label::Entity::delete_many()
            .filter(pr_label::Column::PrId.eq(pr_id))
            .exec(&txn)
            .await
            .context("db: delete PR labels")?;
        merge_queue_entry::Entity::delete_many()
            .filter(merge_queue_entry::Column::PrId.eq(pr_id))
            .exec(&txn)
            .await
            .context("db: delete PR merge queue entry")?;
        PrEntity::delete_by_id(pr_id)
            .exec(&txn)
            .await
            .context("db: delete PR")?;
        txn.commit().await.context("db: commit PR delete")?;
        Ok(PrDeletion::Deleted { blob_keys, queued })
    })
    .await
}
