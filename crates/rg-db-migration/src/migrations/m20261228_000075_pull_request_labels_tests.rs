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
    let repo_c = BASE + 2;
    let label_a_bug = BASE;
    let label_b_bug = BASE + 1;
    let label_c_bug_upper = BASE + 2;
    let pr_a1 = BASE;
    let pr_a2 = BASE + 1;
    let pr_a3 = BASE + 2;
    let pr_a4 = BASE + 3;
    let pr_b1 = BASE + 4;
    let pr_c1 = BASE + 5;
    let pr_c2 = BASE + 6;
    let pr_c3 = BASE + 7;

    let script = format!(
        r#"
        INSERT INTO users (id, username, email, password_hash, created_at, updated_at)
        VALUES ({owner}, 'prlabowner{owner}', 'prlabowner{owner}@example.invalid', '',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO repositories (id, owner_id, name, created_at, updated_at)
        VALUES ({repo_a}, {owner}, 'prlab-a-{repo_a}', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO repositories (id, owner_id, name, created_at, updated_at)
        VALUES ({repo_b}, {owner}, 'prlab-b-{repo_b}', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO repositories (id, owner_id, name, created_at, updated_at)
        VALUES ({repo_c}, {owner}, 'prlab-c-{repo_c}', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);

        INSERT INTO labels (id, repo_id, name, color, description, created_at, updated_at)
        VALUES ({label_a_bug}, {repo_a}, 'bug', '#d73a4a', 'Confirmed defect',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO labels (id, repo_id, name, color, description, created_at, updated_at)
        VALUES ({label_b_bug}, {repo_b}, 'bug', '#112233', NULL,
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO labels (id, repo_id, name, color, description, created_at, updated_at)
        VALUES ({label_c_bug_upper}, {repo_c}, 'Bug', '#abcdef', 'Capitalized existing label',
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
        INSERT INTO pull_requests (id, repo_id, number, title, state, author_id,
                                   head_branch, base_branch, labels, created_at, updated_at)
        VALUES ({pr_c1}, {repo_c}, 1, 'Case mismatch against existing', 'open', {owner},
                'feat-c1', 'main', '["bug","Bug"]',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO pull_requests (id, repo_id, number, title, state, author_id,
                                   head_branch, base_branch, labels, created_at, updated_at)
        VALUES ({pr_c2}, {repo_c}, 2, 'Case pair first', 'open', {owner},
                'feat-c2', 'main', '["Triage"]',
                CURRENT_TIMESTAMP, CURRENT_TIMESTAMP);
        INSERT INTO pull_requests (id, repo_id, number, title, state, author_id,
                                   head_branch, base_branch, labels, created_at, updated_at)
        VALUES ({pr_c3}, {repo_c}, 3, 'Case pair second', 'open', {owner},
                'feat-c3', 'main', '["triage"]',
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
        .query_one_raw(Statement::from_string(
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
        .query_all_raw(Statement::from_string(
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
    let mut pairs: Vec<(String, String)> = rows
        .into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<String>(0).expect("label name"),
                row.try_get_by_index::<String>(1).expect("label color"),
            )
        })
        .collect();
    pairs.sort();
    pairs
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

    // Repo C: case-sensitivity follows the database's own collation on `labels.name`.
    let repo_c = BASE + 2;
    let pr_c1 = BASE + 5;
    let pr_c2 = BASE + 6;
    let pr_c3 = BASE + 7;
    if db.get_database_backend() == sea_orm::DatabaseBackend::MySql {
        // MySQL/MariaDB compare `labels.name` case-insensitively: `"bug"` reuses
        // existing `'Bug'`, and `"triage"` reuses the newly created `'Triage'`.
        assert_eq!(
            scalar::<i64>(
                db,
                &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo_c}")
            )
            .await,
            2,
            "case-insensitive database must reuse existing `Bug` and newly inserted `Triage`"
        );
        assert_eq!(
            pr_label_pairs(db, pr_c1).await,
            vec![("Bug".to_string(), "#abcdef".to_string())]
        );
        assert_eq!(
            pr_label_pairs(db, pr_c2).await,
            vec![("Triage".to_string(), "#ffffff".to_string())]
        );
        assert_eq!(
            pr_label_pairs(db, pr_c3).await,
            vec![("Triage".to_string(), "#ffffff".to_string())]
        );
    } else {
        // SQLite/PostgreSQL compare `labels.name` case-sensitively: distinct cases
        // stay distinct labels.
        assert_eq!(
            scalar::<i64>(
                db,
                &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo_c}")
            )
            .await,
            4
        );
        assert_eq!(
            pr_label_pairs(db, pr_c1).await,
            vec![
                ("Bug".to_string(), "#abcdef".to_string()),
                ("bug".to_string(), "#ffffff".to_string()),
            ]
        );
        assert_eq!(
            pr_label_pairs(db, pr_c2).await,
            vec![("Triage".to_string(), "#ffffff".to_string())]
        );
        assert_eq!(
            pr_label_pairs(db, pr_c3).await,
            vec![("triage".to_string(), "#ffffff".to_string())]
        );
    }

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

async fn exercise_down_and_up(db: &DatabaseConnection) {
    let owner = BASE;
    let repo_a = BASE;
    let pr_a1 = BASE;
    let pr_a2 = BASE + 1;
    let label_a_bug = BASE;
    let pr_created_after_up = BASE + 80;
    let label_docs = BASE + 80;

    // 1. Perform post-migration edits:
    //    - remove `bug` from pr_a1,
    //    - clear all labels from pr_a2,
    //    - create a brand new PR (legacy `labels = NULL`) and assign `docs` to it.
    db.execute_unprepared(&format!(
        "DELETE FROM pr_labels WHERE pr_id = {pr_a1} AND label_id = {label_a_bug}"
    ))
    .await
    .expect("remove bug from pr_a1");
    db.execute_unprepared(&format!("DELETE FROM pr_labels WHERE pr_id = {pr_a2}"))
        .await
        .expect("clear all labels from pr_a2");
    db.execute_unprepared(&format!(
        "INSERT INTO pull_requests (id, repo_id, number, title, state, author_id, \
         head_branch, base_branch, labels, created_at, updated_at) \
         VALUES ({pr_created_after_up}, {repo_a}, 80, 'Created after up', 'open', {owner}, \
         'docs-branch', 'main', NULL, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
    ))
    .await
    .expect("insert post-migration PR");
    db.execute_unprepared(&format!(
        "INSERT INTO labels (id, repo_id, name, color, created_at, updated_at) \
         VALUES ({label_docs}, {repo_a}, 'docs', '#0075ca', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
    ))
    .await
    .expect("insert docs label");
    db.execute_unprepared(&format!(
        "INSERT INTO pr_labels (pr_id, label_id, created_at) \
         VALUES ({pr_created_after_up}, {label_docs}, CURRENT_TIMESTAMP)"
    ))
    .await
    .expect("attach docs label to post-migration PR");

    // 2. On MySQL/MariaDB (`pull_requests.labels` is VARCHAR(255)), verify that
    //    `down` stops before any data loss when a PR's serialized labels exceed
    //    the column's capacity.
    if db.get_database_backend() == sea_orm::DatabaseBackend::MySql {
        let long_a = format!("a{}", "x".repeat(120));
        let long_b = format!("b{}", "y".repeat(120));
        let long_c = format!("c{}", "z".repeat(120));
        let long_id_a = BASE + 81;
        let long_id_b = BASE + 82;
        let long_id_c = BASE + 83;
        for (id, name) in [
            (long_id_a, &long_a),
            (long_id_b, &long_b),
            (long_id_c, &long_c),
        ] {
            db.execute_unprepared(&format!(
                "INSERT INTO labels (id, repo_id, name, color, created_at, updated_at) \
                 VALUES ({id}, {repo_a}, '{name}', '#123456', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
            ))
            .await
            .expect("insert oversized label");
            db.execute_unprepared(&format!(
                "INSERT INTO pr_labels (pr_id, label_id, created_at) \
                 VALUES ({pr_created_after_up}, {id}, CURRENT_TIMESTAMP)"
            ))
            .await
            .expect("attach oversized label");
        }

        let err = super::Migration
            .down(&SchemaManager::new(db))
            .await
            .expect_err("down must refuse when serialized labels exceed VARCHAR(255)");
        let msg = err.to_string();
        assert!(
            msg.contains(&pr_created_after_up.to_string()) && msg.contains("255"),
            "error must name PR id and capacity, got: {msg}"
        );
        assert!(
            SchemaManager::new(db)
                .has_table("pr_labels")
                .await
                .expect("check pr_labels existence"),
            "pr_labels must remain intact after refused rollback"
        );
        assert_eq!(
            pr_label_pairs(db, pr_created_after_up).await.len(),
            4,
            "all four labels must still be present in pr_labels"
        );
        assert_eq!(
            scalar::<Option<String>>(
                db,
                &format!("SELECT labels FROM pull_requests WHERE id = {pr_created_after_up}")
            )
            .await,
            None,
            "legacy column must stay untouched when rollback is refused"
        );

        // Remove oversized labels so the normal down -> up round-trip can proceed.
        db.execute_unprepared(&format!(
            "DELETE FROM labels WHERE id IN ({long_id_a}, {long_id_b}, {long_id_c})"
        ))
        .await
        .expect("clean up oversized labels");
    }

    // 3. Run `down`: must write current labels back to `pull_requests.labels`
    //    and drop `pr_labels`.
    super::Migration
        .down(&SchemaManager::new(db))
        .await
        .expect("down must restore current labels to pull_requests.labels");
    assert!(
        !SchemaManager::new(db)
            .has_table("pr_labels")
            .await
            .expect("check pr_labels dropped"),
        "pr_labels table must be dropped after down"
    );
    assert_eq!(
        scalar::<Option<String>>(
            db,
            &format!("SELECT labels FROM pull_requests WHERE id = {pr_a1}")
        )
        .await
        .as_deref(),
        Some(r#"["imported-only"]"#),
        "removed `bug` must be gone from legacy column after down"
    );
    assert_eq!(
        scalar::<Option<String>>(
            db,
            &format!("SELECT labels FROM pull_requests WHERE id = {pr_a2}")
        )
        .await,
        None,
        "emptied PR must clear legacy column to NULL after down"
    );
    assert_eq!(
        scalar::<Option<String>>(
            db,
            &format!("SELECT labels FROM pull_requests WHERE id = {pr_created_after_up}")
        )
        .await
        .as_deref(),
        Some(r#"["docs"]"#),
        "post-migration PR must carry its labels into legacy column after down"
    );

    // 4. Re-run `up`: post-migration edits must survive the round-trip intact.
    super::Migration
        .up(&SchemaManager::new(db))
        .await
        .expect("re-running up after down must restore edited labels");
    assert_eq!(
        pr_label_pairs(db, pr_a1).await,
        vec![("imported-only".to_string(), "#ffffff".to_string())],
        "removed `bug` must NOT come back after down -> up"
    );
    assert!(
        pr_label_pairs(db, pr_a2).await.is_empty(),
        "emptied PR must stay empty after down -> up"
    );
    assert_eq!(
        pr_label_pairs(db, pr_created_after_up).await,
        vec![("docs".to_string(), "#0075ca".to_string())],
        "newly labeled PR must keep `docs` after down -> up"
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
    // backfill are already committed, while one link, one newly created label,
    // and one case-variant link in repo C are still missing. Restarting `up`
    // must finish cleanly without recreating existing labels.
    let repo_a = BASE;
    let pr_a2 = BASE + 1;
    let pr_b1 = BASE + 4;
    let pr_c3 = BASE + 7;
    db.execute_unprepared(&format!("DELETE FROM pr_labels WHERE pr_id = {pr_b1}"))
        .await
        .expect("remove repo B links to simulate mid-backfill stop");
    db.execute_unprepared(&format!("DELETE FROM pr_labels WHERE pr_id = {pr_c3}"))
        .await
        .expect("remove repo C case-variant link to simulate mid-backfill stop");
    db.execute_unprepared(&format!(
        "DELETE FROM labels WHERE repo_id = {repo_a} AND name = 'second-missing'"
    ))
    .await
    .expect("remove one created label to simulate mid-backfill stop");
    assert_eq!(pr_label_pairs(db, pr_a2).await.len(), 1);
    assert!(pr_label_pairs(db, pr_b1).await.is_empty());
    assert!(pr_label_pairs(db, pr_c3).await.is_empty());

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

    exercise_down_and_up(db).await;
}

#[tokio::test]
async fn down_stops_before_dropping_pr_labels_when_legacy_column_capacity_is_exceeded() {
    let temp = TempDb::new();
    let db = rg_db::connect_with_pool(&temp.url(), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect to throwaway SQLite database");

    // Minimal schema with a bounded VARCHAR(32) legacy `pull_requests.labels`
    // column to exercise the capacity guard deterministically on SQLite as well.
    let setup = r#"
        CREATE TABLE pull_requests (
            id INTEGER PRIMARY KEY,
            repo_id INTEGER NOT NULL,
            labels VARCHAR(32) NULL
        );
        CREATE TABLE labels (
            id INTEGER PRIMARY KEY,
            repo_id INTEGER NOT NULL,
            name VARCHAR(255) NOT NULL
        );
        CREATE TABLE pr_labels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            pr_id INTEGER NOT NULL,
            label_id INTEGER NOT NULL,
            created_at TEXT NOT NULL
        );
        INSERT INTO pull_requests (id, repo_id, labels) VALUES (1, 1, '["old"]');
        INSERT INTO pull_requests (id, repo_id, labels) VALUES (2, 1, NULL);
        INSERT INTO labels (id, repo_id, name) VALUES (1, 1, 'short');
        INSERT INTO labels (id, repo_id, name) VALUES (2, 1, 'aaaaaaaaaaaaaaaaaaaa');
        INSERT INTO labels (id, repo_id, name) VALUES (3, 1, 'bbbbbbbbbbbbbbbbbbbb');
        INSERT INTO pr_labels (pr_id, label_id, created_at) VALUES (1, 1, '2026-12-28T00:00:00Z');
        INSERT INTO pr_labels (pr_id, label_id, created_at) VALUES (2, 2, '2026-12-28T00:00:00Z');
        INSERT INTO pr_labels (pr_id, label_id, created_at) VALUES (2, 3, '2026-12-28T00:00:00Z');
    "#;
    for stmt in setup.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        db.execute_unprepared(stmt).await.expect("setup statement");
    }

    let err = super::Migration
        .down(&SchemaManager::new(&db))
        .await
        .expect_err("down must abort when PR 2 labels JSON exceeds VARCHAR(32)");
    let msg = err.to_string();
    assert!(
        msg.contains("pull request 2") && msg.contains("32"),
        "error should name PR 2 and column limit, got: {msg}"
    );
    assert!(
        SchemaManager::new(&db)
            .has_table("pr_labels")
            .await
            .expect("has_table"),
        "pr_labels must NOT be dropped on refused rollback"
    );
    assert_eq!(
        scalar::<Option<String>>(&db, "SELECT labels FROM pull_requests WHERE id = 1")
            .await
            .as_deref(),
        Some(r#"["old"]"#),
        "PR 1 legacy column must stay untouched because validation happens before any write"
    );
}

async fn pr_label_ids(db: &DatabaseConnection, pr_id: i64) -> Vec<i64> {
    let rows = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT label_id \
                 FROM pr_labels \
                 WHERE pr_id = {pr_id} \
                 ORDER BY label_id ASC"
            ),
        ))
        .await
        .expect("query migrated pr_labels ids");
    rows.into_iter()
        .map(|row| row.try_get_by_index::<i64>(0).expect("label_id"))
        .collect()
}

#[tokio::test]
async fn long_label_names_preserve_distinct_ids_across_import_and_down_up_on_sqlite() {
    let temp = TempDb::new();
    let db = rg_db::connect_with_pool(&temp.url(), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect to throwaway SQLite database");
    migrate_to_just_before(&db).await;

    let long_255 = "a".repeat(255);
    let long_256 = format!("{long_255}b");
    let owner = BASE + 200;
    let repo = BASE + 200;
    let id_255 = BASE + 201;
    let id_256 = BASE + 202;
    let pr_both = BASE + 201;
    let pr_second = BASE + 202;
    let pr_post_second = BASE + 203;
    let pr_post_both = BASE + 204;

    let both_json = serde_json::to_string(&[&long_255, &long_256]).unwrap();
    let second_json = serde_json::to_string(&[&long_256]).unwrap();

    db.execute_unprepared(&format!(
        "INSERT INTO users (id, username, email, password_hash, created_at, updated_at) \
         VALUES ({owner}, 'longowner', 'longowner@example.invalid', '', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
    ))
    .await
    .unwrap();
    db.execute_unprepared(&format!(
        "INSERT INTO repositories (id, owner_id, name, created_at, updated_at) \
         VALUES ({repo}, {owner}, 'long-labels', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
    ))
    .await
    .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO labels (id, repo_id, name, color, description, created_at, updated_at) \
         VALUES (?, ?, ?, '#111111', '255 a', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [id_255.into(), repo.into(), long_255.clone().into()],
    ))
    .await
    .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO labels (id, repo_id, name, color, description, created_at, updated_at) \
         VALUES (?, ?, ?, '#222222', '255 a + b', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [id_256.into(), repo.into(), long_256.clone().into()],
    ))
    .await
    .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO pull_requests (id, repo_id, number, title, state, author_id, \
         head_branch, base_branch, labels, created_at, updated_at) \
         VALUES (?, ?, 1, 'Imported both', 'open', ?, 'f1', 'main', ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [pr_both.into(), repo.into(), owner.into(), both_json.into()],
    ))
    .await
    .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO pull_requests (id, repo_id, number, title, state, author_id, \
         head_branch, base_branch, labels, created_at, updated_at) \
         VALUES (?, ?, 2, 'Imported second', 'open', ?, 'f2', 'main', ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [pr_second.into(), repo.into(), owner.into(), second_json.into()],
    ))
    .await
    .unwrap();

    // Initial `up` on legacy imported data must match full names and preserve both IDs.
    crate::migrations::Migrator::up(&db, Some(1))
        .await
        .expect("apply migration 000075");
    assert_eq!(pr_label_ids(&db, pr_both).await, vec![id_255, id_256]);
    assert_eq!(pr_label_ids(&db, pr_second).await, vec![id_256]);
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo}")
        )
        .await,
        2,
        "must not synthesize extra labels when both full names already exist"
    );

    // Post-`up` assignments (like PATCH) linking id_256 alone and [id_255, id_256],
    // followed by `down -> up`, must preserve exact label IDs on every PR.
    for (pr_id, number, ids) in [
        (pr_post_second, 3i64, vec![id_256]),
        (pr_post_both, 4i64, vec![id_255, id_256]),
    ] {
        db.execute_unprepared(&format!(
            "INSERT INTO pull_requests (id, repo_id, number, title, state, author_id, \
             head_branch, base_branch, labels, created_at, updated_at) \
             VALUES ({pr_id}, {repo}, {number}, 'Post up {number}', 'open', {owner}, \
             'f{number}', 'main', NULL, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
        ))
        .await
        .unwrap();
        for label_id in ids {
            db.execute_unprepared(&format!(
                "INSERT INTO pr_labels (pr_id, label_id, created_at) \
                 VALUES ({pr_id}, {label_id}, CURRENT_TIMESTAMP)"
            ))
            .await
            .unwrap();
        }
    }

    super::Migration
        .down(&SchemaManager::new(&db))
        .await
        .expect("down must serialize full label names");
    super::Migration
        .up(&SchemaManager::new(&db))
        .await
        .expect("second up must restore exact label IDs");

    assert_eq!(pr_label_ids(&db, pr_both).await, vec![id_255, id_256]);
    assert_eq!(pr_label_ids(&db, pr_second).await, vec![id_256]);
    assert_eq!(pr_label_ids(&db, pr_post_second).await, vec![id_256]);
    assert_eq!(pr_label_ids(&db, pr_post_both).await, vec![id_255, id_256]);
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo}")
        )
        .await,
        2
    );
}

#[tokio::test]
async fn missing_long_label_collision_disambiguates_without_merging_and_is_idempotent() {
    let temp = TempDb::new();
    let db = rg_db::connect_with_pool(&temp.url(), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect to throwaway SQLite database");
    migrate_to_just_before(&db).await;

    let long_255 = "a".repeat(255);
    let missing_b = format!("{long_255}b");
    let missing_c = format!("{long_255}c");
    let owner = BASE + 300;
    let repo = BASE + 300;
    let id_255 = BASE + 301;
    let pr_1 = BASE + 301;
    let pr_2 = BASE + 302;

    // Order `missing_b` BEFORE `long_255` to verify exact-match pass runs first.
    let pr1_json = serde_json::to_string(&[&missing_b, &long_255]).unwrap();
    let pr2_json = serde_json::to_string(&[&missing_c]).unwrap();

    db.execute_unprepared(&format!(
        "INSERT INTO users (id, username, email, password_hash, created_at, updated_at) \
         VALUES ({owner}, 'collideowner', 'collideowner@example.invalid', '', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
    ))
    .await
    .unwrap();
    db.execute_unprepared(&format!(
        "INSERT INTO repositories (id, owner_id, name, created_at, updated_at) \
         VALUES ({repo}, {owner}, 'collide-labels', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)"
    ))
    .await
    .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO labels (id, repo_id, name, color, description, created_at, updated_at) \
         VALUES (?, ?, ?, '#111111', 'existing 255', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [id_255.into(), repo.into(), long_255.clone().into()],
    ))
    .await
    .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO pull_requests (id, repo_id, number, title, state, author_id, \
         head_branch, base_branch, labels, created_at, updated_at) \
         VALUES (?, ?, 1, 'Collides with existing', 'open', ?, 'f1', 'main', ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [pr_1.into(), repo.into(), owner.into(), pr1_json.into()],
    ))
    .await
    .unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "INSERT INTO pull_requests (id, repo_id, number, title, state, author_id, \
         head_branch, base_branch, labels, created_at, updated_at) \
         VALUES (?, ?, 2, 'Second distinct long missing', 'open', ?, 'f2', 'main', ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [pr_2.into(), repo.into(), owner.into(), pr2_json.into()],
    ))
    .await
    .unwrap();

    crate::migrations::Migrator::up(&db, Some(1))
        .await
        .expect("apply migration 000075");

    let pr1_ids = pr_label_ids(&db, pr_1).await;
    let pr2_ids = pr_label_ids(&db, pr_2).await;
    assert_eq!(
        pr1_ids.len(),
        2,
        "missing_b must NOT silently merge into id_255"
    );
    assert!(pr1_ids.contains(&id_255));
    let id_b = *pr1_ids.iter().find(|&&id| id != id_255).unwrap();
    assert_eq!(pr2_ids.len(), 1);
    let id_c = pr2_ids[0];
    assert_ne!(id_c, id_255);
    assert_ne!(id_c, id_b);

    let name_b = scalar::<String>(&db, &format!("SELECT name FROM labels WHERE id = {id_b}")).await;
    let name_c = scalar::<String>(&db, &format!("SELECT name FROM labels WHERE id = {id_c}")).await;
    assert_eq!(name_b, format!("{}-2", "a".repeat(253)));
    assert_eq!(name_c, format!("{}-3", "a".repeat(253)));
    assert!(name_b.chars().count() <= 255);
    assert!(name_c.chars().count() <= 255);
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo}")
        )
        .await,
        3
    );

    // Re-running `up` must be idempotent (no `-4` or duplicate labels).
    super::Migration
        .up(&SchemaManager::new(&db))
        .await
        .expect("re-running up must be idempotent");
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM labels WHERE repo_id = {repo}")
        )
        .await,
        3
    );
    assert_eq!(pr_label_ids(&db, pr_1).await, pr1_ids);
    assert_eq!(pr_label_ids(&db, pr_2).await, pr2_ids);
}

/// The labels are shown in the order they are linked in, whichever of them the
/// repository had before. A rollback leaves the column of a pull request nobody has
/// changed the labels of as an import wrote it.
#[tokio::test]
async fn labels_keep_their_order_and_an_unchanged_column_its_text() {
    let temp = TempDb::new();
    let db = rg_db::connect_with_pool(&temp.url(), rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("connect to throwaway SQLite database");
    migrate_to_just_before(&db).await;
    seed(&db).await;
    let mixed = BASE;
    let texts = [
        (mixed, r#"[ "new-label", "bug", "another", "bug", " " ]"#),
        (BASE + 2, "[]"),
        (BASE + 4, r#"["shared-name", "bug"]"#),
    ];
    for (pr_id, text) in texts {
        db.execute_unprepared(&format!(
            "UPDATE pull_requests SET labels = '{text}' WHERE id = {pr_id}"
        ))
        .await
        .unwrap();
    }

    crate::migrations::Migrator::up(&db, Some(1))
        .await
        .expect("apply migration 000075");
    let linked = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            format!(
                "SELECT l.name FROM pr_labels pl JOIN labels l ON l.id = pl.label_id \
                 WHERE pl.pr_id = {mixed} ORDER BY pl.id"
            ),
        ))
        .await
        .unwrap();
    let linked: Vec<String> = linked
        .iter()
        .map(|row| row.try_get_by_index(0).unwrap())
        .collect();
    assert_eq!(linked, ["new-label", "bug", "another"]);

    super::Migration
        .down(&SchemaManager::new(&db))
        .await
        .unwrap();
    for (pr_id, text) in texts {
        let query = format!("SELECT labels FROM pull_requests WHERE id = {pr_id}");
        let kept = scalar::<Option<String>>(&db, &query).await;
        assert_eq!(kept.as_deref(), Some(text));
    }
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
