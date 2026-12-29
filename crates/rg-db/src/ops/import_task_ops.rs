//! Database operations for import tasks.

use anyhow::{Context, Result};
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::*;

use crate::entities::import_task::{self, ActiveModel, Entity as ImportTaskEntity, Model};

/// Statuses in which an import task is still considered "in progress".
/// Whether somebody is still working on one is not in the row: a clone says
/// nothing for as long as it takes. The import's file lock says it
/// (`rg_core::import::abandoned`).
pub const RUNNING_STATUSES: [&str; 3] = ["pending", "cloning", "importing"];

/// Create a new import task.
pub async fn create(db: &DatabaseConnection, model: ActiveModel) -> Result<Model> {
    model.insert(db).await.context("db: create import task")
}

/// Find an import task by ID.
pub async fn find_by_id(db: &DatabaseConnection, id: i64) -> Result<Option<Model>> {
    ImportTaskEntity::find_by_id(id)
        .one(db)
        .await
        .context("db: find import task by id")
}

/// Find the latest import task for a user.
pub async fn find_by_user(db: &DatabaseConnection, user_id: i64, limit: u64) -> Result<Vec<Model>> {
    ImportTaskEntity::find()
        .filter(import_task::Column::UserId.eq(user_id))
        .order_by_desc(import_task::Column::CreatedAt)
        .limit(limit)
        .all(db)
        .await
        .context("db: find import tasks by user")
}

/// Write `change` to an import that is still in progress. `Ok(false)` means it
/// is over, or gone, and nothing was written: whoever declared it over has
/// given its repository free, and what it ended with is not taken back.
async fn write_running(
    db: &DatabaseConnection,
    id: i64,
    what: &'static str,
    change: ActiveModel,
) -> Result<bool> {
    let written = ImportTaskEntity::update_many()
        .set(ActiveModel {
            updated_at: Set(Utc::now()),
            ..change
        })
        .filter(import_task::Column::Id.eq(id))
        .filter(import_task::Column::Status.is_in(RUNNING_STATUSES))
        .exec(db)
        .await
        .context(what)?;
    Ok(written.rows_affected > 0)
}

/// Update status and progress of an import in progress; see [`write_running`].
pub async fn update_progress(
    db: &DatabaseConnection,
    id: i64,
    status: &str,
    progress: i32,
    stage: Option<&str>,
) -> Result<bool> {
    let change = ActiveModel {
        status: Set(status.to_string()),
        progress: Set(progress),
        stage: Set(stage.map(|s| s.to_string())),
        ..Default::default()
    };
    write_running(db, id, "db: update import progress", change).await
}

/// End an import in progress as failed with `error`; see [`write_running`].
pub async fn mark_failed(db: &DatabaseConnection, id: i64, error: &str) -> Result<bool> {
    let change = ActiveModel {
        status: Set("failed".to_string()),
        error: Set(Some(error.to_string())),
        ..Default::default()
    };
    write_running(db, id, "db: mark import failed", change).await
}

/// End an import in progress as failed because somebody stopped it, with the
/// `stage` it had come to; see [`write_running`].
pub async fn mark_stopped(
    db: &DatabaseConnection,
    id: i64,
    error: &str,
    stage: Option<&str>,
) -> Result<bool> {
    let change = ActiveModel {
        status: Set("failed".to_string()),
        error: Set(Some(error.to_string())),
        stage: Set(stage.map(ToString::to_string)),
        ..Default::default()
    };
    write_running(db, id, "db: mark import stopped", change).await
}

/// End an import in progress as completed, with its final stats and the `stage`
/// line it ends on; see [`write_running`].
pub async fn mark_completed(
    db: &DatabaseConnection,
    id: i64,
    stats_json: &str,
    stage: &str,
) -> Result<bool> {
    let change = ActiveModel {
        status: Set("completed".to_string()),
        progress: Set(100),
        stage: Set(Some(stage.to_string())),
        stats: Set(Some(stats_json.to_string())),
        ..Default::default()
    };
    write_running(db, id, "db: mark import completed", change).await
}

/// Name the repository an import in progress goes into; see [`write_running`].
pub async fn set_repo_id(db: &DatabaseConnection, id: i64, repo_id: i64) -> Result<bool> {
    let change = ActiveModel {
        repo_id: Set(Some(repo_id)),
        ..Default::default()
    };
    write_running(db, id, "db: set the repository of an import", change).await
}

/// Delete an import task by ID. `Ok(false)` means no such row.
///
/// The caller's ownership lookup and this `DELETE` are two statements:
/// reporting `rows_affected` is what stops a route from confirming a deletion
/// that a concurrent request had already performed.
pub async fn delete_by_id(db: &DatabaseConnection, id: i64) -> Result<bool> {
    let result = ImportTaskEntity::delete_by_id(id)
        .exec(db)
        .await
        .context("db: delete import task")?;
    Ok(result.rows_affected > 0)
}

/// The imports still in flight against one repository, the oldest first.
///
/// An import names its target in two ways and a gate needs both. A worker that
/// has reached [`set_repo_id`] is linked to the row by `repo_id`; one that has
/// not — every task still `pending` — carries only the `owner/name` pair the
/// request was accepted for, and matching on `repo_id` alone would report an
/// import that has not started resolving yet as no import at all.
///
/// The caller is `rg_core::repo::service`'s deletion quiescence check: an
/// import is a detached `tokio::spawn` that clones the whole upstream into
/// `<owner>/<name>.git`, so a deletion that slips past it leaves bytes under a
/// canonical name nothing owns (card_a3ce6a2363a7).
pub async fn active_for_target(
    db: &DatabaseConnection,
    repo_id: i64,
    target_owner: &str,
    target_name: &str,
) -> Result<Vec<Model>> {
    ImportTaskEntity::find()
        .filter(import_task::Column::Status.is_in(RUNNING_STATUSES))
        .filter(
            Condition::any()
                .add(import_task::Column::RepoId.eq(repo_id))
                .add(
                    Condition::all()
                        .add(import_task::Column::TargetOwner.eq(target_owner))
                        .add(import_task::Column::TargetName.eq(target_name)),
                ),
        )
        .order_by_asc(import_task::Column::Id)
        .all(db)
        .await
        .context("db: list the active import tasks of a repository")
}

/// Import tasks in progress that nothing was written to for `older_than_secs`:
/// the ones worth asking after. An import runs as a detached task and ends with
/// its server, and its row then stays in progress for good. The row does not
/// tell that from a long clone, so the answer is `rg_core::import::abandoned`'s.
pub async fn find_stuck(db: &DatabaseConnection, older_than_secs: i64) -> Result<Vec<Model>> {
    let cutoff = Utc::now() - chrono::Duration::seconds(older_than_secs);
    ImportTaskEntity::find()
        .filter(import_task::Column::Status.is_in(RUNNING_STATUSES))
        .filter(import_task::Column::UpdatedAt.lte(cutoff))
        .order_by_asc(import_task::Column::CreatedAt)
        .all(db)
        .await
        .context("db: find stuck import tasks")
}

/// Atomically fail a stuck import task, but only if it is *still* in a running
/// status and *still* older than the cutoff. The guarded `UPDATE ... WHERE`
/// avoids a race with the owning task legitimately finishing (or a concurrent
/// `update_progress`) between `find_stuck` and this call — a task that just
/// completed is left untouched. Returns `true` when a row was actually failed.
///
/// `stage` is what the row says of how far it got.
pub async fn fail_stuck(
    db: &DatabaseConnection,
    id: i64,
    older_than_secs: i64,
    error: &str,
    stage: Option<&str>,
) -> Result<bool> {
    let cutoff = Utc::now() - chrono::Duration::seconds(older_than_secs);
    let res = ImportTaskEntity::update_many()
        .col_expr(import_task::Column::Status, Expr::value("failed"))
        .col_expr(import_task::Column::Error, Expr::value(error))
        .col_expr(import_task::Column::Stage, Expr::value(stage))
        .col_expr(import_task::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(import_task::Column::Id.eq(id))
        .filter(import_task::Column::Status.is_in(RUNNING_STATUSES))
        .filter(import_task::Column::UpdatedAt.lte(cutoff))
        .exec(db)
        .await
        .context("db: fail stuck import task")?;
    Ok(res.rows_affected > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use sea_orm::{ConnectOptions, Database, Set, Statement};

    async fn setup_test_db() -> DatabaseConnection {
        let mut opt = ConnectOptions::new("sqlite::memory:");
        opt.max_connections(1);
        let db = Database::connect(opt).await.expect("connect in-memory db");
        crate::run_migrations(&db).await.expect("run migrations");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "INSERT INTO users(id, username, email, password_hash, is_admin, is_active, created_at, updated_at) VALUES(1, 'test', 'test@test.com', 'x', 0, 1, '2024-01-01', '2024-01-01')",
        )).await.expect("insert test user");
        db
    }

    /// Insert an import task with an explicit status and `updated_at`.
    async fn insert_task(
        db: &DatabaseConnection,
        status: &str,
        updated_at: chrono::DateTime<Utc>,
    ) -> Model {
        let model = ActiveModel {
            user_id: Set(1),
            repo_id: Set(None),
            platform: Set("github".to_string()),
            source_url: Set("https://example.com/x/y".to_string()),
            target_owner: Set("owner".to_string()),
            target_name: Set("name".to_string()),
            status: Set(status.to_string()),
            progress: Set(0),
            stage: Set(None),
            error: Set(None),
            import_repo: Set(true),
            import_issues: Set(false),
            import_pull_requests: Set(false),
            import_wiki: Set(false),
            import_releases: Set(false),
            import_labels: Set(false),
            import_milestones: Set(false),
            stats: Set(None),
            created_at: Set(updated_at),
            updated_at: Set(updated_at),
            ..Default::default()
        };
        create(db, model).await.expect("insert task")
    }

    #[tokio::test]
    async fn find_stuck_matches_only_old_running_tasks() {
        let db = setup_test_db().await;
        let old = Utc::now() - Duration::seconds(3600);
        let fresh = Utc::now();

        let stuck_cloning = insert_task(&db, "cloning", old).await;
        let stuck_importing = insert_task(&db, "importing", old).await;
        let _fresh_running = insert_task(&db, "importing", fresh).await; // too recent
        let _old_completed = insert_task(&db, "completed", old).await; // terminal
        let _old_failed = insert_task(&db, "failed", old).await; // terminal

        let stuck = find_stuck(&db, 600).await.unwrap();
        let ids: Vec<i64> = stuck.iter().map(|t| t.id).collect();
        assert_eq!(stuck.len(), 2, "only old running tasks are stuck: {ids:?}");
        assert!(ids.contains(&stuck_cloning.id));
        assert!(ids.contains(&stuck_importing.id));
    }

    #[tokio::test]
    async fn fail_stuck_is_guarded_and_idempotent() {
        let db = setup_test_db().await;
        let old = Utc::now() - Duration::seconds(3600);
        let task = insert_task(&db, "cloning", old).await;

        // First call fails it and reports the write.
        assert!(fail_stuck(&db, task.id, 600, "interrupted", None)
            .await
            .unwrap());
        let after = find_by_id(&db, task.id).await.unwrap().unwrap();
        assert_eq!(after.status, "failed");
        assert_eq!(after.error.as_deref(), Some("interrupted"));

        // Second call is a no-op: the task is no longer in a running status.
        assert!(!fail_stuck(&db, task.id, 600, "again", None).await.unwrap());
        let after2 = find_by_id(&db, task.id).await.unwrap().unwrap();
        assert_eq!(
            after2.error.as_deref(),
            Some("interrupted"),
            "not clobbered"
        );
    }

    #[tokio::test]
    async fn fail_stuck_skips_freshly_updated_task() {
        // Guards the race where a task legitimately advanced between find_stuck
        // and fail_stuck: a running task updated just now must not be failed.
        let db = setup_test_db().await;
        let task = insert_task(&db, "importing", Utc::now()).await;
        assert!(!fail_stuck(&db, task.id, 600, "interrupted", None)
            .await
            .unwrap());
        let after = find_by_id(&db, task.id).await.unwrap().unwrap();
        assert_eq!(after.status, "importing");
    }

    /// B7: what an import that was declared over writes afterwards. It ended
    /// `completed` with the reason it had failed for still beside it, and a step
    /// of its progress brought it back to life.
    #[tokio::test]
    async fn an_import_that_is_over_stays_as_it_ended() {
        let db = setup_test_db().await;
        let old = Utc::now() - Duration::seconds(3600);
        let failed = insert_task(&db, "importing", old).await;
        assert!(fail_stuck(&db, failed.id, 600, "interrupted", None)
            .await
            .unwrap());
        let completed = insert_task(&db, "importing", old).await;
        mark_completed(&db, completed.id, "{}", "done")
            .await
            .unwrap();

        for id in [failed.id, completed.id] {
            let before = find_by_id(&db, id).await.unwrap().unwrap();
            for written in [
                update_progress(&db, id, "importing", 40, Some("late")).await,
                mark_completed(&db, id, "{\"late\":1}", "late").await,
                mark_failed(&db, id, "late").await,
                mark_stopped(&db, id, "late", None).await,
                set_repo_id(&db, id, 1).await,
            ] {
                assert!(!written.unwrap(), "the worker is told that it is over");
            }
            assert_eq!(find_by_id(&db, id).await.unwrap().unwrap(), before);
        }
    }
}
