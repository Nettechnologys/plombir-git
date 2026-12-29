//! Migration `m20261228_000075_pull_request_labels` over v0.5.1-shaped data
//! (card_0c40fd9712de):
//! - Reuses existing `(repo_id, name)` repository labels without duplicating
//!   them or overwriting their color/description.
//! - Creates missing labels with `#ffffff` and `NULL` description (matching
//!   import semantics) and links every imported PR name in `pr_labels`.
//! - Keeps `pull_requests.labels` untouched on disk for safe rollback.
//! - Is safe to re-run and safe to resume after a mid-migration interruption
//!   on SQLite, PostgreSQL, MySQL, and MariaDB.

use sea_orm::{ConnectionTrait, DatabaseConnection, Statement, TryGetable};
use sea_orm_migration::{MigrationName, MigrationTrait, MigratorTrait, SchemaManager};

/// Ids above every earlier exclusive-database migration test on the CI jobs.
const BASE: i64 = 9_400;

struct TempDb {
    path: std::path::PathBuf,
}

impl TempDb {
    fn new() -> Self {
        Self {
            path: std::env::temp_dir().join(format!(
                "plombir-git-pr-labels-{}.db",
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

/// Apply every migration before `000075` that the database does not have yet.
async fn migrate_to_just_before(db: &DatabaseConnection) {
    let name = super::Migration.name().to_string();
    let position = crate::migrations::Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == name)
        .unwrap_or_else(|| panic!("{name} must be part of the migration list"));
    let applied = crate::migrations::Migrator::get_applied_migrations(db)
        .await
        .expect("read the applied migrations")
        .len();
    assert!(
        applied <= position,
        "the database already has {name}: an upgrade test needs one that does not"
    );
    let steps = u32::try_from(position - applied).expect("migration count fits in u32");
    if steps > 0 {
        crate::migrations::Migrator::up(db, Some(steps))
            .await
            .expect("migrate to the schema immediately before 000075");
    }
}

/// Seed v0.5.1-shaped repositories, labels, and pull requests whose legacy
/// `pull_requests.labels` column holds imported JSON label arrays.
async fn seed(db: &DatabaseConnection) {
    let owner = BASE;
    let repo_a = BASE;
    let repo_b = BASE + 1;
    let label_a_bug = BASE;
    let label_b_bug = BASE + 1;
    let pr_a1 = BASE;
    let pr_a2 = BASE + 1;
    let pr_a3 = BASE + 2;
    let pr_a4 = BASE + 3;
    let pr_b1 = BASE + 4;

    let script = format!(
        r#"
        INSERT INTO users (id, username, email, password_hash, created_at, updated_at)
        VALUES ({owner}, 'prlabowner{owner}', 'prlabowner{owner}@example.invalid', '',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO repositories (id, owner_id, name, created_at, updated_at)
        VALUES ({repo_a}, {owner}, 'prlab-a-{repo_a}', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO repositories (id, owner_id, name, created_at, updated_at)
        VALUES ({repo_b}, {owner}, 'prlab-b-{repo_b}', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);

        INSERT INTO labels (id, repo_id, name, color, description, created_at, updated_at)
        VALUES ({label_a_bug}, {repo_a}, 'bug', '#d73a4a', 'Confirmed defect',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO labels (id, repo_id, name, color, description, created_at, updated_at)
        VALUES ({label_b_bug}, {repo_b}, 'bug', '#112233', NULL,
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);

        INSERT INTO pull_requests (id, repo_id, number, title, state, author_id,
                                   head_branch, base_branch, labels, created_at, updated_at)
        VALUES ({pr_a1}, {repo_a}, 1, 'Imported PR 1', 'open', {owner},
                'feat-1', 'main', '["bug","imported-only","bug","   "]',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO pull_requests (id, repo_id, number, title, state, author_id,
                                   head_branch, base_branch, labels, created_at, updated_at)
        VALUES ({pr_a2}, {repo_a}, 2, 'Imported PR 2', 'closed', {owner},
                'feat-2', 'main', '["imported-only","second-missing"]',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO pull_requests (id, repo_id, number, title, state, author_id,
                                   head_branch, base_branch, labels, created_at, updated_at)
        VALUES ({pr_a3}, {repo_a}, 3, 'Empty labels PR', 'open', {owner},
                'feat-3', 'main', '[]',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO pull_requests (id, repo_id, number, title, state, author_id,
                                   head_branch, base_branch, labels, created_at, updated_at)
        VALUES ({pr_a4}, {repo_a}, 4, 'Null labels PR', 'open', {owner},
                'feat-4', 'main', NULL,
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO pull_requests (id, repo_id, number, title, state, author_id,
                                   head_branch, base_branch, labels, created_at, updated_at)
        VALUES ({pr_b1}, {repo_b}, 1, 'Repo B PR', 'open', {owner},
                'feat-b', 'main', '["bug","shared-name"]',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        "#
    );

    for statement in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        db.execute_unprepared(statement)
            .await
            .unwrap_or_else(|error| panic!("seed `{statement}`: {error}"));
    }
}

async fn scalar<T: TryGetable>(db: &DatabaseConnection, sql: &str) -> T {
    let row = db
        .query_one(Statement::from_string(
            db.get_database_backend(),
            sql.to_owned(),
        ))
        .await
        .unwrap_or_else(|error| panic!("`{sql}`: {error}"))
        .unwrap_or_else(|| panic!("`{sql}` returned no row"));
    row.try_get_by_index(0)
        .unwrap_or_else(|error| panic!("decode `{sql}`: {error}"))
}

async fn pr_label_pairs(db: &DatabaseConnection, pr_id: i64) -> Vec<(String, String)> {
    let rows = db
        .query_all(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT l.name, l.color \
                 FROM pr_labels pl \
                 JOIN labels l ON l.id = pl.label_id \
                 WHERE pl.pr_id = {pr_id} \
                 ORDER BY l.name ASC"
            ),
        ))
        .await
        .expect("query migrated pr_labels");
    rows.into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<String>(0).expect("label name"),
                row.try_get_by_index::<String>(1).expect("label color"),
            )
        })
        .collect()
}

async fn assert_backfilled_state(db: &DatabaseConnection) {
    let repo_a = BASE;
    let repo_b = BASE + 1;
    let pr_a1 = BASE;
    let pr_a2 = BASE + 1;
    let pr_a3 = BASE + 2;
    let pr_a4 = BASE + 3;
    let pr_b1 = BASE + 4;

    // Existing `bug` in repo A was reused with its original color & description.
    assert_eq!(
        scalar::<i64>(
            db,
            &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo_a} AND name = 'bug'")
        )
        .await,
        1
    );
    assert_eq!(
        scalar::<String>(
            db,
            &format!("SELECT color FROM labels WHERE repo_id = {repo_a} AND name = 'bug'")
        )
        .await,
        "#d73a4a"
    );
    assert_eq!(
        scalar::<Option<String>>(
            db,
            &format!("SELECT description FROM labels WHERE repo_id = {repo_a} AND name = 'bug'")
        )
        .await
        .as_deref(),
        Some("Confirmed defect")
    );

    // Missing labels were created once with default `#ffffff` and NULL description.
    assert_eq!(
        scalar::<i64>(
            db,
            &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo_a}")
        )
        .await,
        3,
        "repo A should have bug + imported-only + second-missing"
    );
    assert_eq!(
        scalar::<Option<String>>(
            db,
            &format!(
                "SELECT description FROM labels WHERE repo_id = {repo_a} AND name = 'imported-only'"
            )
        )
        .await,
        None
    );

    assert_eq!(
        pr_label_pairs(db, pr_a1).await,
        vec![
            ("bug".to_string(), "#d73a4a".to_string()),
            ("imported-only".to_string(), "#ffffff".to_string()),
        ]
    );
    assert_eq!(
        pr_label_pairs(db, pr_a2).await,
        vec![
            ("imported-only".to_string(), "#ffffff".to_string()),
            ("second-missing".to_string(), "#ffffff".to_string()),
        ]
    );
    assert!(pr_label_pairs(db, pr_a3).await.is_empty());
    assert!(pr_label_pairs(db, pr_a4).await.is_empty());

    // Repo B stayed isolated and reused its own `bug` label.
    assert_eq!(
        scalar::<i64>(
            db,
            &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo_b}")
        )
        .await,
        2
    );
    assert_eq!(
        pr_label_pairs(db, pr_b1).await,
        vec![
            ("bug".to_string(), "#112233".to_string()),
            ("shared-name".to_string(), "#ffffff".to_string()),
        ]
    );

    // Legacy column stays on disk untouched for safe rollback.
    assert_eq!(
        scalar::<Option<String>>(
            db,
            &format!("SELECT labels FROM pull_requests WHERE id = {pr_a1}")
        )
        .await
        .as_deref(),
        Some(r#"["bug","imported-only","bug","   "]"#)
    );
}

async fn exercise(db: &DatabaseConnection) {
    assert_backfilled_state(db).await;

    // Re-running the migration directly on an already-migrated schema is a safe
    // no-op (no duplicate labels, no duplicate `pr_labels` rows, no DDL errors).
    super::Migration
        .up(&SchemaManager::new(db))
        .await
        .expect("re-running migration 000075 must be idempotent");
    assert_backfilled_state(db).await;

    // Simulate a mid-migration interruption: table, indexes, and part of the
    // backfill are already committed, while one link and one newly created
    // label are still missing. Restarting `up` must finish cleanly.
    let repo_a = BASE;
    let pr_a2 = BASE + 1;
    let pr_b1 = BASE + 4;
    db.execute_unprepared(&format!("DELETE FROM pr_labels WHERE pr_id = {pr_b1}"))
        .await
        .expect("remove repo B links to simulate mid-backfill stop");
    db.execute_unprepared(&format!(
        "DELETE FROM labels WHERE repo_id = {repo_a} AND name = 'second-missing'"
    ))
    .await
    .expect("remove one created label to simulate mid-backfill stop");
    assert_eq!(pr_label_pairs(db, pr_a2).await.len(), 1);
    assert!(pr_label_pairs(db, pr_b1).await.is_empty());

    super::Migration
        .up(&SchemaManager::new(db))
        .await
        .expect("resuming migration 000075 after mid-backfill interruption must succeed");
    assert_backfilled_state(db).await;

    // Duplicate `(pr_id, label_id)` pair is rejected by the unique index.
    let pr_a1 = BASE;
    let label_a_bug = BASE;
    let duplicate = db
        .execute_unprepared(&format!(
            "INSERT INTO pr_labels (pr_id, label_id, created_at) \
             VALUES ({pr_a1}, {label_a_bug}, CURRENT_TIMESTAMP)"
        ))
        .await;
    assert!(
        duplicate.is_err(),
        "unique index idx_pr_labels_pr_label_unique must reject duplicate pairs"
    );

    // Foreign-key cascades on both `label_id` and `pr_id`.
    let owner = BASE;
    let repo_b = BASE + 1;
    let disposable_pr = BASE + 90;
    let disposable_label = BASE + 90;
    db.execute_unprepared(&format!(
        "INSERT INTO pull_requests (id, repo_id, number, title, state, author_id, \
         head_branch, base_branch, created_at, updated_at) \
         VALUES ({disposable_pr}, {repo_b}, 99, 'Disposable', 'open', {owner}, \
         'tmp', 'main', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
    ))
    .await
    .expect("insert disposable PR");
    db.execute_unprepared(&format!(
        "INSERT INTO labels (id, repo_id, name, color, created_at, updated_at) \
         VALUES ({disposable_label}, {repo_b}, 'disposable', '#abcdef', \
         CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
    ))
    .await
    .expect("insert disposable label");
    db.execute_unprepared(&format!(
        "INSERT INTO pr_labels (pr_id, label_id, created_at) \
         VALUES ({disposable_pr}, {disposable_label}, CURRENT_TIMESTAMP)"
    ))
    .await
    .expect("link disposable label");
    db.execute_unprepared(&format!("DELETE FROM labels WHERE id = {disposable_label}"))
        .await
        .expect("delete disposable label");
    assert_eq!(
        scalar::<i64>(
            db,
            &format!("SELECT COUNT(*) FROM pr_labels WHERE pr_id = {disposable_pr}")
        )
        .await,
        0,
        "deleting a label must cascade to pr_labels"
    );

    let label_b_bug = BASE + 1;
    db.execute_unprepared(&format!(
        "INSERT INTO pr_labels (pr_id, label_id, created_at) \
         VALUES ({disposable_pr}, {label_b_bug}, CURRENT_TIMESTAMP)"
    ))
    .await
    .expect("link bug label to disposable PR");
    db.execute_unprepared(&format!(
        "DELETE FROM pull_requests WHERE id = {disposable_pr}"
    ))
    .await
    .expect("delete disposable PR");
    assert_eq!(
        scalar::<i64>(
            db,
            &format!("SELECT COUNT(*) FROM pr_labels WHERE pr_id = {disposable_pr}")
        )
        .await,
        0,
        "deleting a pull request must cascade to pr_labels"
    );
}

#[tokio::test]
async fn pull_request_labels_backfill_and_resume_on_sqlite() {
    let temp = TempDb::new();
    let db = rg_db::connect_with_pool(&temp.url(), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect to throwaway SQLite database");
    migrate_to_just_before(&db).await;
    seed(&db).await;
    crate::migrations::Migrator::up(&db, Some(1))
        .await
        .expect("apply migration 000075 over v0.5.1 data");
    exercise(&db).await;
}

/// Same v0.5.1 upgrade, idempotency, mid-migration resumption, and FK cascade
/// verification on a real server database (PostgreSQL, MySQL, or MariaDB).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_EXCLUSIVE_DATABASE_URL: a PostgreSQL, MySQL, or MariaDB database without this migration"]
async fn pull_request_labels_backfill_and_resume_on_a_server_database() {
    let url = std::env::var("PLOMBIR_GIT_TEST_EXCLUSIVE_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_EXCLUSIVE_DATABASE_URL must be set");
    assert!(!url.starts_with("sqlite"), "SQLite is covered above");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect to the exclusive test database");
    migrate_to_just_before(&db).await;
    seed(&db).await;
    crate::migrations::Migrator::up(&db, Some(1))
        .await
        .expect("apply migration 000075 over v0.5.1 data");
    exercise(&db).await;
}
