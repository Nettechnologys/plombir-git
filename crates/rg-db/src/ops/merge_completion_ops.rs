//! The end of a merge: the pull request is `merged`, and the issues it closes are
//! closed.
//!
//! Which issues those are was written down when the merge was claimed
//! ([`super::pull_request_ops::claim_merge`]). Both are written in one
//! transaction. When that cannot be, the pull request is marked alone, as the
//! commit is on the branch whatever becomes of the issues, and what is written
//! down stays for [`close_left_issues`].
//!
//! The transaction takes the issues in ascending id, then the pull request. The
//! deletion of a milestone takes them in that order too
//! ([`super::milestone_ops::delete_by_id`]), and so does whoever gives imported
//! issues and pull requests to an account. What a deleted repository leaves goes a
//! table at a time, a statement each. Whoever opens an issue again holds it while
//! taking it off the pull requests that were going to close it.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder, QuerySelect, TransactionTrait,
};

use super::pull_request_ops;
use crate::entities::issue::{self, Model as Issue};
use crate::entities::pull_request::{self, ActiveModel, Model as PullRequest};

/// A pull request that is `merged`.
#[derive(Debug)]
pub struct Completed {
    pub pull_request: PullRequest,
    /// The issues that were open and are closed by its merge. Nobody was told yet.
    pub closed: Vec<Issue>,
}

/// Write `merged` over the row of a `merging` pull request, and close its issues.
/// Whoever calls holds the lock of the merge.
///
/// An error of the `COMMIT` does not say whether it took place, and it may be
/// taking place still. The row alone is written only while it is `merging`. That
/// write waits for the transaction, if it is still there, and finds the row
/// `merged` if it went through; then the issues that name the pull request are the
/// ones it closed.
pub async fn complete(
    db: &DatabaseConnection,
    pr_id: i64,
    merged: ActiveModel,
) -> Result<Completed> {
    match together(db, pr_id, "merging", &merged).await {
        Ok(Some(completed)) => return Ok(completed),
        Ok(None) => {}
        Err(error) => tracing::warn!(
            pr_id,
            error = %format!("{error:#}"),
            "could not close the issues of a merged pull request with it; the pull request is \
             marked alone, and the issues are closed later"
        ),
    }
    let alone = pull_request_ops::change(db, pr_id, Some("merging"), merged).await?;
    let pull_request = pull_request_ops::find_by_id(db, pr_id)
        .await?
        .context("db: the merged PR is gone")?;
    if alone {
        return Ok(Completed {
            pull_request,
            closed: Vec::new(),
        });
    }
    anyhow::ensure!(
        pull_request.state == "merged",
        "db: a PR that was being merged is `{}`",
        pull_request.state
    );
    let closed = issue::Entity::find()
        .filter(issue::Column::RepoId.eq(pull_request.repo_id))
        .filter(issue::Column::State.eq("closed"))
        .filter(issue::Column::ClosedByPullId.eq(pr_id))
        .order_by_asc(issue::Column::Id)
        .all(db)
        .await
        .context("db: find the issues a merge closed")?;
    Ok(Completed {
        pull_request,
        closed,
    })
}

/// Close the issues that could not be closed with the pull request, and return
/// the ones that were open.
pub async fn close_left_issues(db: &DatabaseConnection, pr_id: i64) -> Result<Vec<Issue>> {
    let nothing_else = ActiveModel::default();
    Ok(together(db, pr_id, "merged", &nothing_else)
        .await?
        .map(|completed| completed.closed)
        .unwrap_or_default())
}

/// Close the issues written down for `pr_id`, take them off its row and write
/// `changes` to it, all or nothing. `None`: the pull request is not in `state`, and
/// nothing was written.
async fn together(
    db: &DatabaseConnection,
    pr_id: i64,
    state: &str,
    changes: &ActiveModel,
) -> Result<Option<Completed>> {
    crate::contention::retry_transaction("close the issues of a merge", || async move {
        let mut before = None;
        loop {
            // Before the transaction, which has to begin with a write on SQLite.
            let Some(pr) = pull_request_ops::find_by_id(db, pr_id).await? else {
                return Ok(None);
            };
            // Only a list that has changed is worth another attempt.
            if pr.state != state || before.as_ref() == Some(&pr.closing_issues) {
                return Ok(None);
            }
            let completed = attempt(db, &pr, changes).await?;
            if completed.is_some() {
                return Ok(completed);
            }
            before = Some(pr.closing_issues);
        }
    })
    .await
}

/// [`together`] for `pr` as it was read. `None`: its state or its issues are others
/// by now, and nothing was written. Somebody may have opened one of the issues
/// again, and that one is to stay open.
async fn attempt(
    db: &DatabaseConnection,
    pr: &PullRequest,
    changes: &ActiveModel,
) -> Result<Option<Completed>> {
    let issues = issues_of(db, pr).await?;
    let transaction = db.begin().await.context("db: begin the end of a merge")?;
    let now = chrono::Utc::now();
    let mut closed = Vec::new();
    for id in issues {
        let result = issue::Entity::update_many()
            .col_expr(issue::Column::State, Expr::value("closed"))
            .col_expr(issue::Column::ClosedAt, Expr::value(Some(now)))
            .col_expr(issue::Column::ClosedByPullId, Expr::value(Some(pr.id)))
            .col_expr(issue::Column::UpdatedAt, Expr::value(now))
            .filter(issue::Column::Id.eq(id))
            .filter(issue::Column::State.eq("open"))
            .exec(&transaction)
            .await
            .context("db: close an issue of a merge")?;
        if result.rows_affected == 1 {
            closed.push(id);
        }
    }
    let as_it_was = match &pr.closing_issues {
        Some(closing) => {
            let column = pull_request::Column::ClosingIssues;
            crate::exact::eq(db.get_database_backend(), column, closing)
        }
        None => Condition::all().add(pull_request::Column::ClosingIssues.is_null()),
    };
    let written = pull_request::Entity::update_many()
        .set(changes.clone())
        .col_expr(
            pull_request::Column::ClosingIssues,
            pull_request_ops::no_issues(),
        )
        .filter(pull_request::Column::Id.eq(pr.id))
        .filter(pull_request::Column::State.eq(&pr.state))
        .filter(as_it_was)
        .exec(&transaction)
        .await
        .context("db: write the end of a merge")?;
    if written.rows_affected == 0 {
        transaction
            .rollback()
            .await
            .context("db: roll back the end of a merge")?;
        return Ok(None);
    }
    let closed = if closed.is_empty() {
        Vec::new()
    } else {
        issue::Entity::find()
            .filter(issue::Column::Id.is_in(closed))
            .order_by_asc(issue::Column::Id)
            .all(&transaction)
            .await
            .context("db: read the issues a merge closed")?
    };
    let pull_request = pull_request::Entity::find_by_id(pr.id)
        .one(&transaction)
        .await
        .context("db: read a merged PR")?
        .context("db: the merged PR is gone")?;
    transaction
        .commit()
        .await
        .context("db: commit the end of a merge")?;
    Ok(Some(Completed {
        pull_request,
        closed,
    }))
}

/// The ids of the issues written down for `pr`, ascending.
async fn issues_of(db: &DatabaseConnection, pr: &PullRequest) -> Result<Vec<i64>> {
    let Some(closing) = &pr.closing_issues else {
        return Ok(Vec::new());
    };
    let numbers = pull_request_ops::issues_written_down(closing)?;
    issue::Entity::find()
        .select_only()
        .column(issue::Column::Id)
        .filter(issue::Column::RepoId.eq(pr.repo_id))
        .filter(issue::Column::Number.is_in(numbers))
        .order_by_asc(issue::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .context("db: find the issues a merge closes")
}
