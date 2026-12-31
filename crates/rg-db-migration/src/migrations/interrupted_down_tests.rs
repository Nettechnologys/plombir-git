//! A rollback that was cut off is run again from its first line, and part of what it
//! drops is gone by then: MySQL commits each statement by itself.

use sea_orm::ConnectionTrait;
use sea_orm_migration::{MigratorTrait, SchemaManager};

use super::interrupted_start_tests::names;
use super::Migrator;

struct Rollback {
    migration: &'static str,
    /// What it does, in this order.
    drops: &'static [&'static str],
    indexes: &'static [(&'static str, &'static str)],
    columns: &'static [(&'static str, &'static str)],
}

/// In the order of the migrations.
const ROLLBACKS: &[Rollback] = &[
    Rollback {
        migration: "m20261228_000040_merges_close_issues",
        drops: &[
            "ALTER TABLE issues DROP COLUMN closed_by_pull_id",
            "ALTER TABLE pull_requests DROP COLUMN closing_issues",
        ],
        indexes: &[],
        columns: &[
            ("issues", "closed_by_pull_id"),
            ("pull_requests", "closing_issues"),
        ],
    },
    Rollback {
        migration: "m20261228_000050_ci_log_retention",
        drops: &[
            "DROP INDEX idx_pipeline_jobs_repo_log_end",
            "ALTER TABLE pipeline_jobs DROP COLUMN log_removed_at",
            "ALTER TABLE ci_retention_policies DROP COLUMN log_retention_days",
        ],
        indexes: &[("pipeline_jobs", "idx_pipeline_jobs_repo_log_end")],
        columns: &[
            ("pipeline_jobs", "log_removed_at"),
            ("ci_retention_policies", "log_retention_days"),
        ],
    },
    Rollback {
        migration: "m20261228_000070_job_environment_url",
        drops: &[
            "DROP INDEX idx_pipeline_jobs_environment_url",
            "ALTER TABLE pipeline_jobs DROP COLUMN environment_url",
        ],
        indexes: &[("pipeline_jobs", "idx_pipeline_jobs_environment_url")],
        columns: &[("pipeline_jobs", "environment_url")],
    },
    Rollback {
        migration: "m20261228_000072_oci_upload_account",
        drops: &[
            "DROP INDEX idx_oci_upload_account_id",
            "ALTER TABLE oci_upload DROP COLUMN account_id",
        ],
        indexes: &[("oci_upload", "idx_oci_upload_account_id")],
        columns: &[("oci_upload", "account_id")],
    },
];

#[tokio::test]
async fn a_rollback_that_was_cut_off_can_be_run_again() {
    let root = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", root.path().join("db").display());
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("open the test database");
    let mut applied = 0;
    for rollback in ROLLBACKS {
        let name = rollback.migration;
        let place = names().iter().position(|it| it == name).unwrap();
        let steps = u32::try_from(place + 1 - applied).unwrap();
        Migrator::up(&db, Some(steps)).await.unwrap();
        applied = place + 1;
        let migration = Migrator::migrations().swap_remove(place);
        let manager = SchemaManager::new(&db);
        let left = async || {
            let mut left = Vec::new();
            for (table, index) in rollback.indexes {
                if manager.has_index(table, index).await.unwrap() {
                    left.push(*index);
                }
            }
            for (table, column) in rollback.columns {
                if manager.has_column(table, column).await.unwrap() {
                    left.push(*column);
                }
            }
            left
        };
        for done in 0..=rollback.drops.len() {
            assert_eq!(left().await.len(), rollback.drops.len(), "{name}");
            for drop in &rollback.drops[..done] {
                db.execute_unprepared(drop).await.unwrap();
            }
            let down = migration.down(&manager).await;
            down.unwrap_or_else(|error| panic!("{name} after {done} of its drops: {error}"));
            assert_eq!(left().await, Vec::<&str>::new(), "{name}");
            migration.up(&manager).await.unwrap();
        }
    }
}
