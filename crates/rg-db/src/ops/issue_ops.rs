//! Database operations for issues.

use anyhow::{Context, Result};
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::issue::{self, Entity as IssueEntity, Model as Issue};

/// Find an issue by (repo_id, number).
pub async fn find_by_repo_and_number(
    db: &DatabaseConnection,
    repo_id: i64,
    number: i64,
) -> Result<Option<Issue>> {
    IssueEntity::find()
        .filter(issue::Column::RepoId.eq(repo_id))
        .filter(issue::Column::Number.eq(number))
        .one(db)
        .await
        .context("db: find issue by repo and number")
}

/// Find an issue by ID.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<Issue>> {
    IssueEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find issue by id")
}

/// Hold issue `id` until the end of the transaction `tx`, and read it as it is then.
///
/// After the repository ([`super::administration_ops::lock_repository`]), and before
/// the runs of agents on the issue. On SQLite the first of these has the writer's slot.
pub async fn lock_issue(tx: &DatabaseTransaction, id: i64) -> Result<Option<Issue>> {
    IssueEntity::find_by_id(id)
        .lock_exclusive()
        .one(tx)
        .await
        .context("db: lock an issue")
}

/// Open or close an issue, and say whether it was not in that state yet. One that
/// was keeps the time it was closed at and what closed it. One that is opened is
/// closed by no merge that has begun ([`super::pull_request_ops::keep_issue_open`]),
/// so whoever opens issues calls this in a transaction.
pub async fn set_state(db: &impl ConnectionTrait, id: i64, state: &str) -> Result<bool> {
    let now = chrono::Utc::now();
    let closed_at = (state == "closed").then_some(now);
    let result = IssueEntity::update_many()
        .col_expr(issue::Column::State, Expr::value(state))
        .col_expr(issue::Column::ClosedAt, Expr::value(closed_at))
        .col_expr(
            issue::Column::ClosedByPullId,
            Expr::value(Option::<i64>::None),
        )
        .col_expr(issue::Column::UpdatedAt, Expr::value(now))
        .filter(issue::Column::Id.eq(id))
        .filter(issue::Column::State.ne(state))
        .exec(db)
        .await
        .context("db: set the state of an issue")?;
    if result.rows_affected == 0 {
        return Ok(false);
    }
    if state == "open" {
        let opened: Option<(i64, i64)> = IssueEntity::find_by_id(id)
            .select_only()
            .column(issue::Column::RepoId)
            .column(issue::Column::Number)
            .into_tuple()
            .one(db)
            .await
            .context("db: read an issue that was opened")?;
        if let Some((repo_id, number)) = opened {
            super::pull_request_ops::keep_issue_open(db, repo_id, number).await?;
        }
    }
    Ok(true)
}

/// Find issues by IDs (batch query using IN clause).
/// Returns only existing issues — missing IDs are silently skipped.
pub async fn find_by_ids(db: &impl ConnectionTrait, ids: &[i64]) -> Result<Vec<Issue>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    IssueEntity::find()
        .filter(issue::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await
        .context("db: find issues by ids")
}

/// The numbers every issue of a repository is filed under — what an import
/// receipt compares with the numbers its source listed.
pub async fn numbers_in_repo(db: &DatabaseConnection, repo_id: i64) -> Result<Vec<i64>> {
    IssueEntity::find()
        .select_only()
        .column(issue::Column::Number)
        .filter(issue::Column::RepoId.eq(repo_id))
        .filter(issue::Column::DeletedAt.is_null())
        .into_tuple()
        .all(db)
        .await
        .context("db: list issue numbers of a repository")
}

/// Paginated list of issues for a repo.
/// Returns (data, total) — SQL LIMIT/OFFSET pushed to the database.
///
/// `created_at` alone is not a total order: importing a repository copies the
/// upstream timestamps, and those carry second precision, so a batch filed by
/// a bot shares one value. Ties are then resolved however the engine happens to
/// scan, and `LIMIT/OFFSET` over an order that may differ between two requests
/// serves one issue on two pages and another on none. The primary key breaks
/// every remaining tie.
pub async fn list_by_repo_paginated(
    db: &DatabaseConnection,
    repo_id: i64,
    state: Option<&str>,
    milestone_id: Option<i64>,
    offset: u64,
    limit: u64,
) -> Result<(Vec<Issue>, i64)> {
    let query = page_query(repo_id, state, milestone_id);

    let total = query
        .clone()
        .count(db)
        .await
        .context("db: count issues by repo")? as i64;
    let issues = query
        .offset(offset)
        .limit(limit)
        .all(db)
        .await
        .context("db: list issues by repo (paginated)")?;

    Ok((issues, total))
}

/// The ordered selection [`list_by_repo_paginated`] cuts a page from.
///
/// Its own function so `query_plan_tests` explains the statement the server
/// sends: the `(repo_id[, state], created_at, id)` indexes exist for exactly
/// this filter and order.
pub(crate) fn page_query(
    repo_id: i64,
    state: Option<&str>,
    milestone_id: Option<i64>,
) -> sea_orm::Select<IssueEntity> {
    let mut base = IssueEntity::find().filter(issue::Column::RepoId.eq(repo_id));
    if let Some(s) = state {
        base = base.filter(issue::Column::State.eq(s));
    }
    if let Some(milestone_id) = milestone_id {
        base = base.filter(issue::Column::MilestoneId.eq(milestone_id));
    }
    base.order_by_desc(issue::Column::CreatedAt)
        .order_by_desc(issue::Column::Id)
}

/// Get the next issue number for a repo: one past the larger of the highest
/// live number and the highest number a deletion retired (or 1 if neither).
///
/// The answer stops being true the moment anyone else inserts: this read and
/// the write that uses it are separate statements, and `(repo_id, number)` is
/// UNIQUE (`idx_issues_repo_number`). A caller that inserts under this number
/// must therefore treat a backend-confirmed UNIQUE violation as "someone took
/// it, re-read and take the next one" rather than as a failed create — see
/// `rg_core::issue::service::insert_with_repo_number`.
///
/// Generic over the connection so the read can be made inside the same
/// transaction as the insert it feeds.
pub async fn next_number<C>(db: &C, repo_id: i64) -> Result<i64>
where
    C: ConnectionTrait,
{
    let max = IssueEntity::find()
        .filter(issue::Column::RepoId.eq(repo_id))
        .order_by_desc(issue::Column::Number)
        .one(db)
        .await
        .context("db: get max issue number")?;
    // A deleted number stays spent: the floor is the highest one a deletion
    // retired, which the live rows no longer show.
    let retired = crate::ops::repo_number_floor_ops::retired_up_to(
        db,
        repo_id,
        crate::ops::repo_number_floor_ops::NumberSpace::Issue,
    )
    .await?;
    Ok(Ord::max(max.map_or(0, |m| m.number), retired) + 1)
}

/// Delete an issue and retire its number, which is never handed out again; its
/// comments, labels and the rest of what hangs off it go with it by foreign key.
/// Returns the keys of the files its attachments leave in the blob storage, or `None`
/// when the issue was already gone. `by` is who asks, an administrator of its
/// repository `repo_id`, see [`super::administration_ops::begin_in_repository`].
pub async fn delete_with_attachments(
    db: &DatabaseConnection,
    by: Option<i64>,
    repo_id: i64,
    id: i64,
) -> Result<Option<Vec<String>>> {
    use crate::entities::{attachment, issue_comment};

    crate::contention::retry_transaction("delete issue", || async move {
        let txn = super::administration_ops::begin_in_repository(db, repo_id, by).await?;
        let Some(issue) = IssueEntity::find_by_id(id)
            .filter(issue::Column::RepoId.eq(repo_id))
            .lock_exclusive()
            .one(&txn)
            .await
            .context("db: lock issue")?
        else {
            return Ok(None);
        };
        crate::ops::repo_number_floor_ops::retire(
            &txn,
            repo_id,
            crate::ops::repo_number_floor_ops::NumberSpace::Issue,
            issue.number,
        )
        .await?;
        // Held, so that nobody attaches anything to them any more.
        let comments: Vec<i64> = issue_comment::Entity::find()
            .select_only()
            .column(issue_comment::Column::Id)
            .filter(issue_comment::Column::IssueId.eq(id))
            .lock_exclusive()
            .into_tuple()
            .all(&txn)
            .await
            .context("db: lock issue comments")?;
        let blob_keys = crate::ops::attachment_ops::delete_all(
            &txn,
            &[
                (attachment::Column::IssueId, &[id]),
                (attachment::Column::IssueCommentId, &comments),
            ],
        )
        .await?;
        IssueEntity::delete_by_id(id)
            .exec(&txn)
            .await
            .context("db: delete issue")?;
        txn.commit().await.context("db: commit issue delete")?;
        Ok(Some(blob_keys))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::issue::ActiveModel;
    use chrono::Utc;
    use sea_orm::Set;

    async fn setup_test_db() -> DatabaseConnection {
        use sea_orm::{ConnectOptions, Database, Statement};
        let mut opt = ConnectOptions::new("sqlite::memory:");
        opt.max_connections(1);
        let db = Database::connect(opt)
            .await
            .expect("connect to in-memory db");
        crate::run_migrations(&db).await.expect("run migrations");
        // Insert minimal user + repos to satisfy FK constraints
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) VALUES(1, 'test', 'test@test.com', 'x', 0, 1, '2024-01-01', '2024-01-01')",
        )).await.expect("insert test user");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) VALUES(1, 1, 'testrepo', 0, 'main', 0, 0, '2024-01-01', '2024-01-01')",
        )).await.expect("insert test repo 1");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO repositories(id, owner_id, name, is_private, default_branch, stars_count, forks_count, created_at, updated_at) VALUES(2, 1, 'testrepo2', 0, 'main', 0, 0, '2024-01-01', '2024-01-01')",
        )).await.expect("insert test repo 2");
        db
    }

    async fn create_test_issue(
        db: &DatabaseConnection,
        repo_id: i64,
        number: i64,
        title: &str,
    ) -> Issue {
        let model = ActiveModel {
            id: sea_orm::NotSet,
            repo_id: Set(repo_id),
            number: Set(number),
            title: Set(title.to_string()),
            body: Set(None),
            state: Set("open".to_string()),
            author_id: Set(1),
            assignee_id: Set(None),
            milestone_id: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            closed_at: Set(None),
            deleted_at: Set(None),
            original_author: sea_orm::NotSet,
            original_author_id: sea_orm::NotSet,
            original_service: sea_orm::NotSet,
            closed_by_pull_id: sea_orm::NotSet,
        };
        model.insert(db).await.expect("create test issue")
    }

    #[tokio::test]
    async fn test_find_by_ids_empty() {
        let db = setup_test_db().await;
        let result = find_by_ids(&db, &[]).await.unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn test_find_by_ids_single() {
        let db = setup_test_db().await;
        let issue = create_test_issue(&db, 1, 1, "test issue").await;

        let result = find_by_ids(&db, &[issue.id]).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, issue.id);
        assert_eq!(result[0].title, "test issue");
    }

    #[tokio::test]
    async fn test_find_by_ids_multiple() {
        let db = setup_test_db().await;
        let i1 = create_test_issue(&db, 1, 1, "issue 1").await;
        let _i2 = create_test_issue(&db, 1, 2, "issue 2").await;
        let i3 = create_test_issue(&db, 2, 1, "other repo").await;

        // Query i1 and i3, skip i2
        let result = find_by_ids(&db, &[i1.id, i3.id]).await.unwrap();
        assert_eq!(result.len(), 2);
        let titles: Vec<&str> = result.iter().map(|i| i.title.as_str()).collect();
        assert!(titles.contains(&"issue 1"));
        assert!(titles.contains(&"other repo"));
    }

    #[tokio::test]
    async fn test_find_by_ids_nonexistent() {
        let db = setup_test_db().await;
        let issue = create_test_issue(&db, 1, 1, "exists").await;

        // Query existing + non-existing IDs
        let result = find_by_ids(&db, &[issue.id, 99999]).await.unwrap();
        assert_eq!(result.len(), 1); // only existing returned
        assert_eq!(result[0].id, issue.id);
    }

    #[tokio::test]
    async fn test_find_by_repo_and_number() {
        let db = setup_test_db().await;
        create_test_issue(&db, 1, 5, "repo 1 #5").await;
        create_test_issue(&db, 2, 5, "repo 2 #5").await;

        let r1 = find_by_repo_and_number(&db, 1, 5).await.unwrap();
        assert!(r1.is_some());
        assert_eq!(r1.unwrap().title, "repo 1 #5");

        let r2 = find_by_repo_and_number(&db, 2, 5).await.unwrap();
        assert!(r2.is_some());
        assert_eq!(r2.unwrap().title, "repo 2 #5");

        let none = find_by_repo_and_number(&db, 1, 99).await.unwrap();
        assert!(none.is_none());
    }
}
