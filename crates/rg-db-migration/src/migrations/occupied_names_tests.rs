//! A migration finds the name of its column or index already taken.
//!
//! Its own work, left by an interrupted run, is what `resumable` looks for. A
//! name says nothing about whose work it is, though: accepting any column
//! called `head_repo_id` records the migration as applied over a schema it did
//! not make, and no later start looks again. These tests put something else
//! under the name first and expect a refusal that leaves the database as it
//! was (review of card_54ae1f314149 and card_eccda2fd5010, R1).

use std::time::Duration;

use rg_db::test_support::assert_writer_stays_blocked;
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement, TransactionTrait};
use sea_orm_migration::prelude::*;

use super::interrupted_start_tests::{
    applied, difference, is_seeded, names, seed_before, snapshot, tables, wipe,
};
use super::m20260813_000003_oci_tags_name_manifests::move_the_tags_on_mysql;
use super::m20261226_000003_identifiers_keep_their_case_mysql::case_sensitive_collation;
use super::resumable::{add_column_if_absent, create_index_if_absent};
use super::Migrator;

async fn open(url: &str) -> DatabaseConnection {
    rg_db::connect_with_pool(url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("open the test database")
}

/// Something under a name that `migration` is about to use.
struct Occupied {
    migration: &'static str,
    /// Run after every migration before it. `{string}` is the type the
    /// migrations give a column of text without a length, `{cased}` the one of
    /// a column that tells `A` from `a`, `{counted}` a primary key the database
    /// counts up.
    by: &'static [&'static str],
    /// What the refusal has to name.
    named: &'static str,
}

const HEAD_REPO: &str = "m20260511_000001_add_pr_head_repo_id";
const RUNNER_SCOPE: &str = "m20260901_000001_scope_runners_to_repositories";
const LFS_COMPRESSION: &str = "m20260427_000001_add_lfs_compression";
const USER_AUTH: &str = "m20260607_000006_alter_users_auth";
const OAUTH_UNIQUE: &str = "m20260608_000002_oauth_accounts_unique";
const INTEGRATION_AUTHOR: &str = "m20261226_000004_integrations_name_their_author";
const PACKAGE_NAME_KEY: &str = "m20261226_000005_package_name_key";
const IMPORTED_OBJECTS: &str = "m20261226_000007_imported_objects";
const NAMES_BY_BYTES: &str = "m20261226_000018_names_unique_by_their_bytes_mysql";
const WITHHELD_PUSHES: &str = "m20261226_000013_withheld_pushes_and_concurrency_keys";
const QUEUE_OF_A_REPOSITORY: &str = "m20261226_000015_queue_of_a_repository";
const AGENT_CREATES_ISSUES: &str = "m20261229_000077_agent_create_issues";

const FOREIGN: &[Occupied] = &[
    Occupied {
        migration: HEAD_REPO,
        by: &["ALTER TABLE pull_requests ADD COLUMN head_repo_id VARCHAR(20) NULL"],
        named: "head_repo_id",
    },
    Occupied {
        migration: HEAD_REPO,
        by: &["ALTER TABLE pull_requests ADD COLUMN head_repo_id BIGINT NOT NULL DEFAULT 0"],
        named: "head_repo_id",
    },
    Occupied {
        migration: HEAD_REPO,
        by: &["ALTER TABLE pull_requests ADD COLUMN head_repo_id BIGINT NULL DEFAULT 1"],
        named: "head_repo_id",
    },
    Occupied {
        migration: HEAD_REPO,
        by: &[
            "ALTER TABLE pull_requests ADD COLUMN head_repo_id BIGINT NULL",
            "CREATE INDEX idx_pull_requests_head_repo_id ON pull_requests (repo_id)",
        ],
        named: "idx_pull_requests_head_repo_id",
    },
    Occupied {
        migration: IMPORTED_OBJECTS,
        by: &["ALTER TABLE pull_requests ADD COLUMN head_is_external VARCHAR(20) NULL"],
        named: "head_is_external",
    },
    Occupied {
        migration: IMPORTED_OBJECTS,
        by: &[
            "CREATE TABLE imported_objects (id BIGINT NOT NULL PRIMARY KEY, \
               repo_id BIGINT NOT NULL)",
        ],
        named: "imported_objects",
    },
    // Text that reads like something else once its quotes are off: like having
    // no default, like a cast, like the same word without the quotes in it.
    Occupied {
        migration: LFS_COMPRESSION,
        by: &["ALTER TABLE lfs_objects ADD COLUMN compression {string} NULL DEFAULT 'NULL'"],
        named: "compression",
    },
    Occupied {
        migration: USER_AUTH,
        by: &[
            "ALTER TABLE users ADD COLUMN auth_provider VARCHAR(20) NOT NULL \
               DEFAULT 'local::x'",
        ],
        named: "auth_provider",
    },
    Occupied {
        migration: USER_AUTH,
        by: &[
            "ALTER TABLE users ADD COLUMN auth_provider VARCHAR(20) NOT NULL \
               DEFAULT '''local'''",
        ],
        named: "auth_provider",
    },
    // Not unique: the migration exists to forbid the second row. The table had
    // this name until m20260712_000015.
    Occupied {
        migration: OAUTH_UNIQUE,
        by: &["CREATE INDEX uq_oauth_accounts_provider_uid \
             ON o_auth_accounts (provider, provider_user_id)"],
        named: "uq_oauth_accounts_provider_uid",
    },
    Occupied {
        migration: OAUTH_UNIQUE,
        by: &["CREATE UNIQUE INDEX uq_oauth_accounts_provider_uid \
             ON o_auth_accounts (provider_user_id, provider)"],
        named: "uq_oauth_accounts_provider_uid",
    },
    // A runner that would outlive its repository, without any reference and
    // with one that does not cascade. (MySQL reads the second as the first.)
    Occupied {
        migration: RUNNER_SCOPE,
        by: &["ALTER TABLE runners ADD COLUMN repo_id BIGINT NULL"],
        named: "repo_id",
    },
    Occupied {
        migration: RUNNER_SCOPE,
        by: &["ALTER TABLE runners ADD COLUMN repo_id BIGINT NULL REFERENCES repositories(id)"],
        named: "repo_id",
    },
    // An author that is no account, and one whose deletion would take the
    // integration along. (MySQL reads the second as the first.)
    Occupied {
        migration: INTEGRATION_AUTHOR,
        by: &["ALTER TABLE webhooks ADD COLUMN created_by_id BIGINT NULL"],
        named: "created_by_id",
    },
    Occupied {
        migration: INTEGRATION_AUTHOR,
        by: &[
            "ALTER TABLE push_mirrors ADD COLUMN created_by_id BIGINT NULL \
             REFERENCES users(id) ON DELETE CASCADE",
        ],
        named: "created_by_id",
    },
    Occupied {
        migration: PACKAGE_NAME_KEY,
        by: &["ALTER TABLE packages ADD COLUMN protocol_name_key BIGINT NULL"],
        named: "protocol_name_key",
    },
    // An index that lets two packages have one name, and one that would refuse
    // nothing the migration is about.
    Occupied {
        migration: PACKAGE_NAME_KEY,
        by: &[
            "ALTER TABLE packages ADD COLUMN protocol_name_key {cased} NULL",
            "CREATE INDEX uq_packages_registry_protocol_name_key \
             ON packages (package_registry_id, protocol_name_key)",
        ],
        named: "uq_packages_registry_protocol_name_key",
    },
    Occupied {
        migration: PACKAGE_NAME_KEY,
        by: &[
            "ALTER TABLE packages ADD COLUMN protocol_name_key {cased} NULL",
            "CREATE UNIQUE INDEX uq_packages_registry_protocol_name_key \
             ON packages (package_registry_id, id)",
        ],
        named: "uq_packages_registry_protocol_name_key",
    },
    // Every account instead of the ones being deleted.
    Occupied {
        migration: "m20261226_000014_lookup_indexes",
        by: &["CREATE INDEX idx_users_retired ON users (id)"],
        named: "idx_users_retired",
    },
    Occupied {
        migration: QUEUE_OF_A_REPOSITORY,
        by: &["ALTER TABLE pipeline_jobs ADD COLUMN repo_id INTEGER NOT NULL DEFAULT 0"],
        named: "repo_id",
    },
    // The name a migration comes to last. What it does before that would stay
    // on MySQL (card_4b9f18cf0011).
    Occupied {
        migration: INTEGRATION_AUTHOR,
        by: &["CREATE INDEX idx_push_mirrors_created_by ON push_mirrors (id)"],
        named: "idx_push_mirrors_created_by",
    },
    Occupied {
        migration: PACKAGE_NAME_KEY,
        by: &["CREATE INDEX uq_packages_registry_protocol_name_key ON packages (id)"],
        named: "uq_packages_registry_protocol_name_key",
    },
    Occupied {
        migration: "m20261226_000011_pipeline_job_attempts",
        by: &["ALTER TABLE pipeline_jobs ADD COLUMN log_kept_bytes VARCHAR(20) NULL"],
        named: "log_kept_bytes",
    },
    Occupied {
        migration: "m20261226_000022_live_log_next",
        by: &["ALTER TABLE pipeline_jobs ADD COLUMN live_log_next VARCHAR(20) NULL"],
        named: "live_log_next",
    },
    Occupied {
        migration: "m20261228_000020_pipelines_name_their_sender",
        by: &["ALTER TABLE pipelines ADD COLUMN sender_id VARCHAR(20) NULL"],
        named: "sender_id",
    },
    Occupied {
        migration: WITHHELD_PUSHES,
        by: &["ALTER TABLE pipelines ADD COLUMN concurrency_key BIGINT NULL"],
        named: "concurrency_key",
    },
    Occupied {
        migration: WITHHELD_PUSHES,
        by: &["CREATE INDEX idx_pipelines_repo_concurrency_key ON pipelines (id)"],
        named: "idx_pipelines_repo_concurrency_key",
    },
    Occupied {
        migration: QUEUE_OF_A_REPOSITORY,
        by: &["CREATE INDEX idx_pipeline_jobs_repo_status ON pipeline_jobs (id)"],
        named: "idx_pipeline_jobs_repo_status",
    },
    // A table somebody else made. It has the columns of the index, and not the
    // ones the server is going to write.
    Occupied {
        migration: "m20261226_000002_branch_pushes",
        by: &[
            "CREATE TABLE branch_pushes (id BIGINT NOT NULL PRIMARY KEY, \
               repository_id BIGINT NOT NULL, new_sha VARCHAR(64) NOT NULL)",
        ],
        named: "branch_pushes",
    },
    Occupied {
        migration: WITHHELD_PUSHES,
        by: &[
            "CREATE TABLE withheld_pushes (id BIGINT NOT NULL PRIMARY KEY, \
               repository_id BIGINT NOT NULL, commit_sha VARCHAR(64) NOT NULL, \
               ref_key VARCHAR(64) NOT NULL)",
        ],
        named: "withheld_pushes",
    },
    Occupied {
        migration: "m20261226_000016_runner_job_stops",
        by: &[
            "CREATE TABLE runner_job_stops (job_id BIGINT NOT NULL PRIMARY KEY, \
               repo_id BIGINT NOT NULL, concurrency_key VARCHAR(64) NOT NULL, \
               held_until TIMESTAMP NOT NULL)",
        ],
        named: "runner_job_stops",
    },
    // In the second of its two tables: the first has to stay as it was.
    Occupied {
        migration: "m20261228_000010_mirror_timed_out_passes",
        by: &["ALTER TABLE push_mirrors ADD COLUMN timed_out_passes VARCHAR(20) NULL"],
        named: "timed_out_passes",
    },
    Occupied {
        migration: "m20261228_000040_merges_close_issues",
        by: &["ALTER TABLE issues ADD COLUMN closed_by_pull_id VARCHAR(20) NULL"],
        named: "closed_by_pull_id",
    },
    Occupied {
        migration: "m20261228_000050_ci_log_retention",
        by: &["ALTER TABLE pipeline_jobs ADD COLUMN log_removed_at BIGINT NULL"],
        named: "log_removed_at",
    },
    Occupied {
        migration: "m20261228_000050_ci_log_retention",
        by: &["CREATE INDEX idx_pipeline_jobs_repo_log_end ON pipeline_jobs (id)"],
        named: "idx_pipeline_jobs_repo_log_end",
    },
    Occupied {
        migration: "m20261228_000060_pipeline_job_turns",
        by: &[
            "CREATE TABLE pipeline_job_turns (job_id BIGINT NOT NULL PRIMARY KEY, \
               repo_id BIGINT NOT NULL, concurrency_key VARCHAR(64) NOT NULL, \
               place BIGINT NOT NULL)",
        ],
        named: "pipeline_job_turns",
    },
    Occupied {
        migration: "m20261228_000070_job_environment_url",
        by: &["ALTER TABLE pipeline_jobs ADD COLUMN environment_url BIGINT NULL"],
        named: "environment_url",
    },
    Occupied {
        migration: "m20261228_000070_job_environment_url",
        by: &["CREATE INDEX idx_pipeline_jobs_environment_url ON pipeline_jobs (id)"],
        named: "idx_pipeline_jobs_environment_url",
    },
    Occupied {
        migration: "m20261228_000071_job_in_place_of",
        by: &["ALTER TABLE pipeline_jobs ADD COLUMN in_place_of VARCHAR(20) NULL"],
        named: "in_place_of",
    },
    Occupied {
        migration: "m20261228_000072_oci_upload_account",
        by: &["ALTER TABLE oci_upload ADD COLUMN account_id VARCHAR(20) NULL"],
        named: "account_id",
    },
    Occupied {
        migration: "m20261228_000072_oci_upload_account",
        by: &["CREATE INDEX idx_oci_upload_account_id ON oci_upload (id)"],
        named: "idx_oci_upload_account_id",
    },
    Occupied {
        migration: "m20261228_000073_agent_run_questions",
        by: &[
            "CREATE TABLE agent_run_questions (id BIGINT NOT NULL PRIMARY KEY, \
               run_id BIGINT NOT NULL, body TEXT NOT NULL)",
        ],
        named: "agent_run_questions",
    },
    Occupied {
        migration: "m20261228_000073_agent_run_questions",
        by: &["ALTER TABLE agent_runs ADD COLUMN answer_comment_id VARCHAR(20) NULL"],
        named: "answer_comment_id",
    },
    Occupied {
        migration: "m20261229_000074_ci_cache_scope_and_key",
        by: &["ALTER TABLE ci_cache_entries ADD COLUMN scope_hash BIGINT NULL"],
        named: "scope_hash",
    },
    Occupied {
        migration: "m20261229_000074_ci_cache_scope_and_key",
        by: &["CREATE INDEX idx_ci_cache_entries_prefix_lookup ON ci_cache_entries (id)"],
        named: "idx_ci_cache_entries_prefix_lookup",
    },
    Occupied {
        migration: AGENT_CREATES_ISSUES,
        by: &["ALTER TABLE agent_profiles ADD COLUMN max_issues_per_run VARCHAR(20) NULL"],
        named: "max_issues_per_run",
    },
    Occupied {
        migration: AGENT_CREATES_ISSUES,
        by: &[
            "CREATE TABLE agent_run_created_issues (id BIGINT NOT NULL PRIMARY KEY, \
               run_id BIGINT NOT NULL)",
        ],
        named: "agent_run_created_issues",
    },
    // All of the table but what counts its key: no row without an `id` would go in.
    Occupied {
        migration: AGENT_CREATES_ISSUES,
        by: &["CREATE TABLE agent_run_created_issues (\
               id BIGINT NOT NULL PRIMARY KEY, \
               run_id BIGINT NOT NULL, \
               attempt_id BIGINT NOT NULL, \
               issue_id BIGINT NULL, \
               FOREIGN KEY (run_id) REFERENCES agent_runs (id) ON DELETE CASCADE, \
               FOREIGN KEY (attempt_id) REFERENCES agent_run_attempts (id) ON DELETE CASCADE, \
               FOREIGN KEY (issue_id) REFERENCES issues (id) ON DELETE SET NULL)"],
        named: "AUTO_INCREMENT",
    },
    Occupied {
        migration: AGENT_CREATES_ISSUES,
        by: &[
            "CREATE TABLE agent_run_created_issues (\
               id {counted}, \
               run_id BIGINT NOT NULL, \
               attempt_id BIGINT NOT NULL, \
               issue_id BIGINT NULL, \
               FOREIGN KEY (run_id) REFERENCES agent_runs (id) ON DELETE CASCADE, \
               FOREIGN KEY (attempt_id) REFERENCES agent_run_attempts (id) ON DELETE CASCADE, \
               FOREIGN KEY (issue_id) REFERENCES issues (id) ON DELETE SET NULL)",
            "CREATE INDEX idx_agent_run_created_issues_run ON agent_run_created_issues (id)",
        ],
        named: "idx_agent_run_created_issues_run",
    },
];

/// What gets in the way everywhere but on MySQL: an index of another table.
const NOT_ON_MYSQL: &[Occupied] = &[Occupied {
    migration: AGENT_CREATES_ISSUES,
    by: &[
        "CREATE TABLE somebody_elses (id BIGINT NOT NULL PRIMARY KEY)",
        "CREATE INDEX idx_agent_run_created_issues_issue ON somebody_elses (id)",
    ],
    named: "an index on `somebody_elses`",
}];

/// What only MySQL has, or only there gets in the way of a migration.
const ON_MYSQL: &[Occupied] = &[
    // A foreign key of another table: the name is one for the whole database.
    Occupied {
        migration: AGENT_CREATES_ISSUES,
        by: &[
            "CREATE TABLE somebody_elses (id BIGINT NOT NULL PRIMARY KEY, \
               run_id BIGINT NOT NULL, \
               CONSTRAINT fk_agent_run_created_issues_run_id \
                 FOREIGN KEY (run_id) REFERENCES agent_runs (id))",
        ],
        named: "a key of `somebody_elses`",
    },
    // The key in a collation that takes `JSONStream` and `jsonstream` for one
    // name.
    Occupied {
        migration: PACKAGE_NAME_KEY,
        by: &[
            "ALTER TABLE packages ADD COLUMN protocol_name_key VARCHAR(255) \
               CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci NULL",
        ],
        named: "protocol_name_key",
    },
    // Bytes nobody computes, too few of them, and those of something else.
    Occupied {
        migration: NAMES_BY_BYTES,
        by: &["ALTER TABLE wiki_pages ADD COLUMN title_exact VARBINARY(1020) NULL"],
        named: "title_exact",
    },
    Occupied {
        migration: NAMES_BY_BYTES,
        by: &[
            "ALTER TABLE wiki_pages ADD COLUMN title_exact VARBINARY(100) \
               GENERATED ALWAYS AS (CAST(title AS BINARY)) VIRTUAL",
        ],
        named: "title_exact",
    },
    Occupied {
        migration: NAMES_BY_BYTES,
        by: &[
            "ALTER TABLE wiki_pages ADD COLUMN title_exact VARBINARY(1020) \
               GENERATED ALWAYS AS (CAST(LOWER(title) AS BINARY)) VIRTUAL",
        ],
        named: "title_exact",
    },
    // An index that refuses no second name. The table is the last one the
    // migration comes to, and the first ones have to stay as they were too.
    Occupied {
        migration: NAMES_BY_BYTES,
        by: &[
            "ALTER TABLE wiki_pages ADD COLUMN title_exact VARBINARY(1020) \
               GENERATED ALWAYS AS (CAST(title AS BINARY)) VIRTUAL",
            "CREATE INDEX idx_wiki_repo_title_exact ON wiki_pages (repo_id, title_exact)",
        ],
        named: "idx_wiki_repo_title_exact",
    },
    // The index the migration takes the uniqueness from, over other columns.
    Occupied {
        migration: NAMES_BY_BYTES,
        by: &["ALTER TABLE wiki_pages DROP INDEX idx_wiki_repo_title, \
               ADD INDEX idx_wiki_repo_title (repo_id)"],
        named: "idx_wiki_repo_title",
    },
];

/// `oci_tag` as an interrupted run leaves it, except that `latest` names
/// another image than `oci_manifest` says.
const OTHER_TAG: Occupied = Occupied {
    migration: "m20260813_000003_oci_tags_name_manifests",
    by: &[
        "INSERT INTO oci_manifest (id, oci_repository_id, digest, tag, media_type, size, \
                                   manifest_json, schema_version, push_by, created_at, updated_at) \
         VALUES (2, 1, 'sha256:bb', NULL, 'application/json', 2, '{}', 2, 7, \
                 '2026-01-02 00:00:00', '2026-01-02 00:00:00')",
        "CREATE TABLE oci_tag (id BIGINT NOT NULL PRIMARY KEY, oci_repository_id BIGINT NOT NULL, \
                               tag VARCHAR(255) NOT NULL, oci_manifest_id BIGINT NOT NULL, \
                               created_at TIMESTAMP NOT NULL, updated_at TIMESTAMP NOT NULL)",
        "CREATE UNIQUE INDEX idx_oci_tag_repo_tag ON oci_tag (oci_repository_id, tag)",
        "INSERT INTO oci_tag (id, oci_repository_id, tag, oci_manifest_id, created_at, updated_at) \
         VALUES (1, 1, 'latest', 2, '2026-01-02 00:00:00', '2026-01-02 00:00:00')",
    ],
    named: "latest",
};

/// Apply every migration before `migration`, answering how many that is.
async fn migrate_up_to(db: &DatabaseConnection, migration: &str) -> usize {
    let names = names();
    let before = names
        .iter()
        .position(|name| name == migration)
        .unwrap_or_else(|| panic!("{migration} is not a migration"));
    // The rows of one seed refer to those of the seeds before it.
    let mut applied = 0;
    for (stop, name) in names.iter().enumerate().take(before + 1) {
        if stop != before && !(is_seeded(migration) && is_seeded(name)) {
            continue;
        }
        if stop > applied {
            let steps = <u32 as TryFrom<_>>::try_from(stop - applied).expect("fewer than 2^32");
            Migrator::up(db, Some(steps))
                .await
                .unwrap_or_else(|error| panic!("apply what is before {migration}: {error}"));
        }
        applied = stop;
        seed_before(db, name).await;
    }
    before
}

/// Run the statements that take a name, on the database as a migration finds it.
async fn occupy(db: &DatabaseConnection, by: &[&str]) {
    let string = match db.get_database_backend() {
        DatabaseBackend::MySql => "VARCHAR(255)",
        _ => "VARCHAR",
    };
    let cased = match db.get_database_backend() {
        DatabaseBackend::MySql => {
            let manager = SchemaManager::new(db);
            let collation = case_sensitive_collation(manager.get_connection())
                .await
                .expect("a collation that keeps case");
            format!("VARCHAR(255) CHARACTER SET utf8mb4 COLLATE {collation}")
        }
        _ => string.to_owned(),
    };
    let counted = match db.get_database_backend() {
        DatabaseBackend::MySql => "BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY",
        DatabaseBackend::Postgres => "BIGSERIAL NOT NULL PRIMARY KEY",
        _ => "INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT",
    };
    for statement in by {
        let statement = statement
            .replace("{string}", string)
            .replace("{counted}", counted)
            .replace("{cased}", &cased);
        db.execute_unprepared(&statement)
            .await
            .unwrap_or_else(|error| panic!("`{statement}`: {error}"));
    }
}

/// The columns a migration would have made itself, with a default of `NULL`
/// spelled out: that is no default, and the migration goes on.
async fn accept_a_default_of_null(db: &DatabaseConnection) {
    let before = migrate_up_to(db, LFS_COMPRESSION).await;
    occupy(
        db,
        &[
            "ALTER TABLE lfs_objects ADD COLUMN compression {string} NULL DEFAULT NULL",
            "ALTER TABLE lfs_objects ADD COLUMN compressed_size BIGINT NULL",
        ],
    )
    .await;
    Migrator::up(db, Some(1))
        .await
        .expect("both columns are what the migration makes");
    assert_eq!(applied(db).await, before + 1);
}

#[tokio::test]
async fn a_default_of_null_is_no_default() {
    accept_a_default_of_null(&open("sqlite::memory:").await).await;
}

/// Run `case` on an empty database and answer what went wrong, if anything.
async fn check_refusal(db: &DatabaseConnection, case: &Occupied) -> Result<(), String> {
    let before = migrate_up_to(db, case.migration).await;
    occupy(db, case.by).await;
    let found = snapshot(db).await;

    let setup = case.by.join("; ");
    let Err(error) = Migrator::up(db, Some(1)).await else {
        return Err(format!("{} accepted `{setup}`", case.migration));
    };
    let error = error.to_string();
    if !error.contains(case.named) {
        return Err(format!("`{setup}` was refused without its name: {error}"));
    }
    let left = snapshot(db).await;
    if left != found {
        return Err(format!(
            "refusing `{setup}` changed the database: {}",
            difference(&found, &left)
        ));
    }
    if applied(db).await != before {
        return Err(format!("`{setup}` was refused and recorded all the same"));
    }
    Ok(())
}

/// [`check_refusal`] of a migration that asks for every name before it changes
/// anything. SQLite and PostgreSQL take back what a refused migration has done, so
/// this one runs without the transaction that would.
async fn check_refusal_comes_first(db: &DatabaseConnection, case: &Occupied) -> Result<(), String> {
    assert_eq!(case.migration, AGENT_CREATES_ISSUES);
    migrate_up_to(db, case.migration).await;
    occupy(db, case.by).await;
    let found = snapshot(db).await;
    let setup = case.by.join("; ");
    let refused = super::m20261229_000077_agent_create_issues::Migration
        .up(&SchemaManager::new(db))
        .await;
    let Err(error) = refused else {
        return Err(format!("{} accepted `{setup}`", case.migration));
    };
    let error = error.to_string();
    if !error.contains(case.named) {
        return Err(format!("`{setup}` was refused without its name: {error}"));
    }
    let left = snapshot(db).await;
    if left != found {
        return Err(format!(
            "`{setup}` was refused after the first change: {}",
            difference(&found, &left)
        ));
    }
    Ok(())
}

/// The cases of the migration [`check_refusal_comes_first`] is about, on `backend`.
fn of_created_issues(backend: DatabaseBackend) -> impl Iterator<Item = &'static Occupied> {
    let own = match backend {
        DatabaseBackend::MySql => ON_MYSQL,
        _ => NOT_ON_MYSQL,
    };
    FOREIGN
        .iter()
        .chain(own)
        .filter(|case| case.migration == AGENT_CREATES_ISSUES)
}

fn report(wrong: &[String]) {
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_name_taken_by_something_else_stops_the_migration() {
    let mut wrong = Vec::new();
    for case in FOREIGN.iter().chain(NOT_ON_MYSQL) {
        let db = open("sqlite::memory:").await;
        wrong.extend(check_refusal(&db, case).await.err());
    }
    for case in of_created_issues(DatabaseBackend::Sqlite) {
        let db = open("sqlite::memory:").await;
        wrong.extend(check_refusal_comes_first(&db, case).await.err());
    }
    report(&wrong);
}

/// The column goes away for good, so the name it holds has to be in the new
/// table first — and the table naming another image for it does not count (R2).
#[tokio::test]
async fn a_tag_that_names_another_image_keeps_the_column_it_came_from() {
    let db = open("sqlite::memory:").await;
    report(check_refusal(&db, &OTHER_TAG).await.err().as_slice());
}

/// Every kind of column and index the migrations add through the helpers, added
/// twice. The second call meets the server's own account of the first, so a
/// spelling the comparison does not know shows up here as a false refusal —
/// on a database where nothing is wrong.
async fn add_everything_twice(db: &DatabaseConnection) {
    let manager = SchemaManager::new(db);
    db.execute_unprepared("CREATE TABLE helper_probe (id BIGINT NOT NULL PRIMARY KEY)")
        .await
        .expect("create the probe table");
    let table = || Alias::new("helper_probe");
    let column = |name: &str| ColumnDef::new(Alias::new(name));
    let columns = || {
        [
            column("role")
                .string_len(20)
                .not_null()
                .default("Local")
                .to_owned(),
            column("dn").string_len(512).null().to_owned(),
            column("position").string().null().to_owned(),
            column("codes").text().null().to_owned(),
            column("enabled")
                .boolean()
                .not_null()
                .default(false)
                .to_owned(),
            column("attempts")
                .integer()
                .not_null()
                .default(0)
                .to_owned(),
            column("repo").big_integer().null().to_owned(),
            column("kept")
                .big_integer()
                .not_null()
                .default(0)
                .to_owned(),
            column("seen_at")
                .timestamp_with_time_zone()
                .null()
                .to_owned(),
            column("changed_at").date_time().null().to_owned(),
        ]
    };
    let indexes = || {
        [
            (
                "probe_plain",
                Index::create().col(Alias::new("repo")).to_owned(),
            ),
            (
                "probe_unique",
                Index::create()
                    .unique()
                    .col(Alias::new("role"))
                    .col(Alias::new("position"))
                    .col(Alias::new("repo"))
                    .to_owned(),
            ),
            // MySQL has no partial index: a migration has to ask it for a plain one.
            ("probe_partial", {
                let mut index = Index::create().col(Alias::new("id")).to_owned();
                if db.get_database_backend() != DatabaseBackend::MySql {
                    index.and_where(Expr::col(Alias::new("seen_at")).is_not_null());
                }
                index
            }),
        ]
    };
    for time in ["first", "second"] {
        for mut definition in columns() {
            add_column_if_absent(&manager, table(), &mut definition)
                .await
                .unwrap_or_else(|error| {
                    panic!("{time} time, `{}`: {error}", definition.get_column_name())
                });
        }
        for (name, index) in indexes() {
            create_index_if_absent(&manager, table(), name, index)
                .await
                .unwrap_or_else(|error| panic!("{time} time, `{name}`: {error}"));
        }
    }
}

#[tokio::test]
async fn what_a_migration_added_itself_is_accepted() {
    add_everything_twice(&open("sqlite::memory:").await).await;
}

/// Both of the above on a real server. It empties the database it is given, so
/// it takes the variable of `interrupted_start_tests` and, like that test,
/// refuses a database that is not empty.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL: an empty PostgreSQL or MySQL database for this test alone"]
async fn a_server_database_keeps_what_it_finds_under_a_migrations_name() {
    let url = std::env::var("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL must be set");
    let db = open(&url).await;
    assert_eq!(
        tables(&db).await,
        Vec::<String>::new(),
        "this test drops every table of its database and only starts on an empty one"
    );

    add_everything_twice(&db).await;
    wipe(&db).await;
    accept_a_default_of_null(&db).await;
    wipe(&db).await;
    let mut wrong = Vec::new();
    let own = match db.get_database_backend() {
        DatabaseBackend::MySql => ON_MYSQL,
        _ => NOT_ON_MYSQL,
    };
    for case in FOREIGN.iter().chain([&OTHER_TAG]).chain(own) {
        wrong.extend(check_refusal(&db, case).await.err());
        wipe(&db).await;
    }
    for case in of_created_issues(db.get_database_backend()) {
        wrong.extend(check_refusal_comes_first(&db, case).await.err());
        wipe(&db).await;
    }
    report(&wrong);
}

/// Sessions waiting for a table that another one holds.
async fn waiting_for_a_table(db: &DatabaseConnection) -> i64 {
    let backend = db.get_database_backend();
    let query = match backend {
        DatabaseBackend::MySql => {
            "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
             WHERE DB = DATABASE() AND STATE = 'Waiting for table metadata lock'"
        }
        _ => "SELECT COUNT(*) FROM pg_locks WHERE NOT granted AND locktype = 'relation'",
    };
    db.query_one_raw(Statement::from_string(backend, query))
        .await
        .expect("ask who waits")
        .expect("a count is one row")
        .try_get_by_index(0)
        .expect("a count")
}

/// Move the tags once more, with the old server saving one at the worst moment:
/// it has to wait, and then hear that the column is gone.
async fn nobody_saves_a_tag_before_the_drop(
    db: &DatabaseConnection,
    old_server: &DatabaseConnection,
) {
    for statement in [
        "ALTER TABLE oci_manifest ADD COLUMN tag VARCHAR(255) NULL",
        "CREATE UNIQUE INDEX idx_oci_manifest_tag ON oci_manifest (oci_repository_id, tag)",
    ] {
        db.execute_unprepared(statement)
            .await
            .unwrap_or_else(|error| panic!("`{statement}`: {error}"));
    }
    let save = {
        let old_server = old_server.clone();
        async move {
            old_server
                .execute_unprepared("UPDATE oci_manifest SET tag = 'too-late' WHERE id = 90")
                .await
                .map(|done| done.rows_affected())
        }
    };
    let (sender, receiver) = tokio::sync::oneshot::channel();
    move_the_tags_on_mysql(db, true, || async move {
        let mut save = tokio::spawn(save);
        assert_writer_stays_blocked(&mut save, "a tag was saved into the column about to go").await;
        assert!(sender.send(save).is_ok(), "the test waits for the save");
    })
    .await
    .expect("move the tags");
    let saved = receiver
        .await
        .expect("the migration reached the drop")
        .await
        .expect("the save does not panic");
    let refusal = saved.expect_err("the save wrote to a column that is gone");
    assert!(refusal.to_string().contains("tag"), "{refusal}");
}

/// A server of the previous version may still be saving an image while the
/// tags move to a table of their own. A tag it was told is saved has to be in
/// the new table: the column it was written to is about to go (RR2).
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL: an empty PostgreSQL or MySQL database for this test alone"]
async fn a_server_database_keeps_a_tag_saved_while_the_tags_move() {
    let url = std::env::var("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL must be set");
    let db = open(&url).await;
    assert_eq!(
        tables(&db).await,
        Vec::<String>::new(),
        "this test drops every table of its database and only starts on an empty one"
    );
    migrate_up_to(&db, OTHER_TAG.migration).await;

    // The old server is in the middle of a push: its transaction has written to
    // the table, so nothing can change the table's columns until it ends.
    let old_server = open(&url).await;
    let push = old_server.begin().await.expect("begin the push");
    push.execute_unprepared("UPDATE oci_manifest SET size = size WHERE id = -1")
        .await
        .expect("take hold of the table");

    let migrating = tokio::spawn({
        let db = db.clone();
        async move { Migrator::up(&db, Some(1)).await }
    });
    let watching = open(&url).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while waiting_for_a_table(&watching).await == 0 {
            assert!(
                !migrating.is_finished(),
                "the migration did not wait for the push"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the migration reaches the table the push holds");

    push.execute_unprepared(
        "INSERT INTO oci_manifest (id, oci_repository_id, digest, tag, media_type, size, \
                                   manifest_json, schema_version, push_by, created_at, updated_at) \
         VALUES (90, 1, 'sha256:ee', 'saved-late', 'application/json', 2, '{}', 2, 7, \
                 '2026-01-03 00:00:00', '2026-01-03 00:00:00')",
    )
    .await
    .expect("the push saves its tag");
    push.commit().await.expect("commit the push");
    migrating
        .await
        .expect("the migration does not panic")
        .expect("the migration goes on after the push");

    // Between the last look at the tags and the drop there is nothing to wait
    // for, so the test holds the migration there. MySQL only: PostgreSQL keeps
    // its lock until the transaction ends, whatever happens in between.
    if db.get_database_backend() == DatabaseBackend::MySql {
        nobody_saves_a_tag_before_the_drop(&db, &old_server).await;
    }

    let kept = watching
        .query_one_raw(Statement::from_string(
            watching.get_database_backend(),
            "SELECT oci_manifest_id FROM oci_tag \
             WHERE oci_repository_id = 1 AND tag = 'saved-late'",
        ))
        .await
        .expect("look for the tag")
        .map(|row| row.try_get_by_index::<i64>(0).expect("a manifest id"));
    wipe(&db).await;
    assert_eq!(
        kept,
        Some(90),
        "the push was told its tag is saved, and the migration dropped it"
    );
}

#[tokio::test]
#[ignore = "requires an empty PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL"]
async fn cache_migration_replays_and_rejects_conflicting_columns() {
    let db = open(&std::env::var("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL").unwrap()).await;
    assert!(tables(&db).await.is_empty());
    let manager = SchemaManager::new(&db);
    db.execute_unprepared(
        "CREATE TABLE ci_cache_entries (id BIGINT PRIMARY KEY,repo_id BIGINT NOT NULL)",
    )
    .await
    .unwrap();
    let migration = super::m20261229_000074_ci_cache_scope_and_key::Migration;
    for _ in 0..2 {
        migration.up(&manager).await.unwrap();
        migration.up(&manager).await.unwrap();
        migration.down(&manager).await.unwrap();
        assert!(!manager
            .has_column("ci_cache_entries", "scope_hash")
            .await
            .unwrap());
    }
    let column = if db.get_database_backend() == DatabaseBackend::Postgres {
        "cache_key VARCHAR(512) COLLATE \"default\" NULL"
    } else {
        "cache_key_exact VARBINARY(2048) NULL"
    };
    db.execute_unprepared(&format!("ALTER TABLE ci_cache_entries ADD COLUMN {column}"))
        .await
        .unwrap();
    let why = migration.up(&manager).await.unwrap_err().to_string();
    assert!(
        why.contains(column.split_whitespace().next().unwrap()),
        "{why}"
    );
    assert!(!manager
        .has_column("ci_cache_entries", "scope_hash")
        .await
        .unwrap());
    db.execute_unprepared("DROP TABLE ci_cache_entries")
        .await
        .unwrap();
}
