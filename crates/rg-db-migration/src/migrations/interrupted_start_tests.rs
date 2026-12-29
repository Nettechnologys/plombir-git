//! card_54ae1f314149, card_eccda2fd5010: a process killed while it migrates
//! leaves a database the next start can continue.
//!
//! On SQLite the test does not guess at a moment. What a crash can leave behind
//! is decided by the write-ahead log: recovery replays it up to a commit and
//! drops the rest, so the possible databases are exactly one per commit. The
//! tests migrate with checkpoints off, rebuild the database file as it stood
//! after **every** commit, and start again from each of them.
//!
//! A server database outlives the process, so there the run itself is stopped:
//! right after the server has answered a statement, before the migration can
//! send the next one. MySQL has committed that statement by then if it was
//! DDL; PostgreSQL drops the whole run.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, QueryResult, Statement, TransactionTrait,
};
use sea_orm_migration::MigratorTrait;

use super::{Migrator, UpstreamRunner};

/// How many broken starts one failure message lists.
const LISTED: usize = 12;

/// How many broken migrations the server test finds before it stops: each one
/// costs a clean run up to the migration after it.
const SERVER_FAILURES: usize = 6;

pub(super) fn names() -> Vec<String> {
    Migrator::migrations()
        .iter()
        .map(|migration| migration.name().to_owned())
        .collect()
}

async fn open(url: &str) -> DatabaseConnection {
    rg_db::connect_with_pool(url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 1)
        .await
        .expect("open the test database")
}

fn sqlite_url(path: &Path) -> String {
    format!("sqlite://{}?mode=rwc", path.display())
}

/// Rows for a migration that moves data, put in place just before it.
struct Seed {
    before: &'static str,
    /// Answers a row once the seed is in, and still does after the migration.
    planted: &'static str,
    rows: &'static [&'static str],
}

/// The dates are fixed, so two runs can be compared row by row.
const SEEDS: &[Seed] = &[
    // Tagged and untagged images, and one tag name in two repositories.
    Seed {
        before: "m20260813_000003_oci_tags_name_manifests",
        planted: "SELECT id FROM users WHERE id = 7",
        rows: &[
            "INSERT INTO users (id, username, email, password_hash, created_at, updated_at) \
             VALUES (7, 'publisher', 'publisher@example.invalid', '', \
                     '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
            "INSERT INTO oci_repository (id, repo_id, namespace, owner_id, created_at, updated_at) \
             VALUES (1, 1, 'publisher/image', 7, '2026-01-01 00:00:00', '2026-01-01 00:00:00'), \
                    (2, 2, 'publisher/other', 7, '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
            "INSERT INTO oci_manifest (id, oci_repository_id, digest, tag, media_type, size, \
                                       manifest_json, schema_version, push_by, created_at, \
                                       updated_at) \
             VALUES (1, 1, 'sha256:aa', 'latest', 'application/json', 2, '{}', 2, 7, \
                     '2026-01-01 01:00:00', '2026-01-01 02:00:00'), \
                    (3, 1, 'sha256:cc', NULL, 'application/json', 2, '{}', 2, NULL, \
                     '2026-01-01 03:00:00', '2026-01-01 04:00:00'), \
                    (4, 2, 'sha256:dd', 'latest', 'application/json', 2, '{}', 2, 7, \
                     '2026-01-01 05:00:00', '2026-01-01 06:00:00')",
        ],
    },
    // A comment that stays and one whose issue is gone, each with a file.
    Seed {
        before: "m20261007_000003_issue_comments_reference_their_issue",
        planted: "SELECT id FROM attachments WHERE id = 2",
        rows: &[
            "INSERT INTO repositories (id, owner_id, name, created_at, updated_at) \
             VALUES (1, 7, 'image', '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
            "INSERT INTO issues (id, repo_id, number, title, author_id, created_at, updated_at) \
             VALUES (1, 1, 1, 'A bug', 7, '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
            "INSERT INTO issue_comments (id, issue_id, author_id, body, created_at, updated_at) \
             VALUES (1, 1, 7, 'stays', '2026-01-01 00:00:00', '2026-01-01 00:00:00'), \
                    (2, 999, 7, 'issue gone', '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
            "INSERT INTO attachments (id, uuid, repo_id, uploader_id, issue_comment_id, filename, \
                                      blob_key, content_type, size, download_count, created_at) \
             VALUES (1, 'a1', 1, 7, 1, 'one.log', 'attachments/1', 'text/plain', 5, 0, \
                     '2026-01-01 00:00:00'), \
                    (2, 'a2', 1, 7, 2, 'two.log', 'attachments/2', 'text/plain', 5, 0, \
                     '2026-01-01 00:00:00')",
        ],
    },
    // The same for a review and its comments.
    Seed {
        before: "m20261127_000003_reviews_reference_their_pull_request",
        planted: "SELECT id FROM attachments WHERE id = 4",
        rows: &[
            "INSERT INTO pull_requests (id, repo_id, number, title, author_id, head_branch, \
                                        base_branch, created_at, updated_at) \
             VALUES (1, 1, 2, 'A change', 7, 'feature', 'main', \
                     '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
            "INSERT INTO pr_reviews (id, pr_id, repo_id, reviewer_id, action, created_at) \
             VALUES (1, 1, 1, 7, 'comment', '2026-01-01 00:00:00'), \
                    (2, 999, 1, 7, 'approve', '2026-01-01 00:00:00')",
            "INSERT INTO review_comments (id, review_id, pr_id, author_id, path, body, \
                                          created_at, updated_at) \
             VALUES (1, 1, 1, 7, 'a.rs', 'stays', \
                     '2026-01-01 00:00:00', '2026-01-01 00:00:00'), \
                    (2, 2, 999, 7, 'a.rs', 'pull request gone', \
                     '2026-01-01 00:00:00', '2026-01-01 00:00:00')",
            "INSERT INTO attachments (id, uuid, repo_id, uploader_id, review_comment_id, filename, \
                                      blob_key, content_type, size, download_count, created_at) \
             VALUES (3, 'a3', 1, 7, 1, 'three.log', 'attachments/3', 'text/plain', 5, 0, \
                     '2026-01-01 00:00:00'), \
                    (4, 'a4', 1, 7, 2, 'four.log', 'attachments/4', 'text/plain', 5, 0, \
                     '2026-01-01 00:00:00')",
        ],
    },
    // Pipelines of one group in two spellings, a finished one, and the locks of
    // both spellings.
    Seed {
        before: "m20261226_000013_withheld_pushes_and_concurrency_keys",
        planted: "SELECT id FROM pipelines WHERE id = 3",
        rows: &[
            "INSERT INTO pipelines (id, repo_id, commit_sha, ref_name, status, trigger_type, \
                                    concurrency_group, created_at) \
             VALUES (1, 1, 'aa', 'main', 'running', 'push', 'Деплой', '2026-01-01 00:00:00'), \
                    (2, 1, 'aa', 'main', 'pending', 'push', 'деплой', '2026-01-01 00:00:00'), \
                    (3, 1, 'aa', 'main', 'success', 'push', 'деплой', '2026-01-01 00:00:00')",
            "INSERT INTO pipeline_concurrency_locks (id, repo_id, group_name, touched_at) \
             VALUES (1, 1, 'Деплой', '2026-01-01 00:00:00'), \
                    (2, 1, 'other', '2026-01-01 00:00:00')",
        ],
    },
    // A job that waits and one that has finished, in those pipelines.
    Seed {
        before: "m20261226_000015_queue_of_a_repository",
        planted: "SELECT id FROM pipeline_jobs WHERE id = 2",
        rows: &[
            "INSERT INTO pipeline_stages (id, pipeline_id, name, stage_order, status) \
             VALUES (1, 2, 'test', 0, 'pending'), (2, 3, 'test', 0, 'success')",
            "INSERT INTO pipeline_jobs (id, stage_id, name, script, status) \
             VALUES (1, 1, 'test', 'true', 'pending'), (2, 2, 'test', 'true', 'success')",
        ],
    },
];

/// Whether there are rows to put in place before `migration`.
pub(super) fn is_seeded(migration: &str) -> bool {
    SEEDS.iter().any(|seed| seed.before == migration)
}

/// Put the rows for `next` in place, unless they already are. One transaction,
/// so a crash image holds all of them or none.
pub(super) async fn seed_before(db: &DatabaseConnection, next: &str) {
    let Some(seed) = SEEDS.iter().find(|seed| seed.before == next) else {
        return;
    };
    let planted = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            seed.planted.to_owned(),
        ))
        .await
        .expect("look for the seeded rows");
    if planted.is_some() {
        return;
    }
    let transaction = db.begin().await.expect("begin the seed");
    for statement in seed.rows {
        transaction
            .execute_unprepared(statement)
            .await
            .unwrap_or_else(|error| panic!("seed `{statement}`: {error}"));
    }
    transaction.commit().await.expect("commit the seed");
}

/// What the catalogue of each database says about its schema, one query per
/// kind of object. Every row becomes one line; a `table <name> …` line is what
/// [`snapshot`] looks for before it reads the rows of that table.
fn catalogue(backend: DatabaseBackend) -> &'static [&'static str] {
    match backend {
        DatabaseBackend::Sqlite => &["SELECT type, name, 'on', tbl_name, sql FROM sqlite_master \
             WHERE name NOT LIKE 'sqlite_%'"],
        DatabaseBackend::MySql => &[
            "SELECT 'table', TABLE_NAME, ENGINE, TABLE_COLLATION FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE()",
            "SELECT 'column', TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, \
                    COLLATION_NAME, EXTRA, GENERATION_EXPRESSION \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE()",
            "SELECT 'index', TABLE_NAME, INDEX_NAME, CAST(SEQ_IN_INDEX AS CHAR), COLUMN_NAME, \
                    EXPRESSION, CAST(SUB_PART AS CHAR), CAST(NON_UNIQUE AS CHAR), INDEX_TYPE \
             FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE()",
            "SELECT 'reference', k.TABLE_NAME, k.CONSTRAINT_NAME, k.COLUMN_NAME, \
                    k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, r.DELETE_RULE, \
                    r.UPDATE_RULE \
             FROM information_schema.KEY_COLUMN_USAGE k \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
               ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
              AND r.TABLE_NAME = k.TABLE_NAME AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
             WHERE k.TABLE_SCHEMA = DATABASE()",
            "SELECT 'check', CONSTRAINT_NAME, CHECK_CLAUSE \
             FROM information_schema.CHECK_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE()",
            "SELECT 'trigger', TRIGGER_NAME, EVENT_OBJECT_TABLE, ACTION_TIMING, \
                    EVENT_MANIPULATION, ACTION_STATEMENT \
             FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE()",
        ],
        DatabaseBackend::Postgres => &[
            "SELECT 'table', tablename::text, 'exists' FROM pg_tables WHERE schemaname = 'public'",
            "SELECT 'column', table_name::text, column_name::text, udt_name::text, \
                    character_maximum_length::text, is_nullable::text, column_default::text, \
                    generation_expression::text \
             FROM information_schema.columns WHERE table_schema = 'public'",
            "SELECT 'index', indexdef FROM pg_indexes WHERE schemaname = 'public'",
            "SELECT 'constraint', conrelid::regclass::text, conname::text, \
                    pg_get_constraintdef(oid) \
             FROM pg_constraint WHERE connamespace = 'public'::regnamespace",
            "SELECT 'trigger', pg_get_triggerdef(oid) FROM pg_trigger WHERE NOT tgisinternal",
            "SELECT 'function', proname::text, prosrc FROM pg_proc \
             WHERE pronamespace = 'public'::regnamespace",
        ],
        _ => unreachable!("no other database is supported"),
    }
}

/// One row as words. MySQL hands some catalogue columns over as bytes.
fn words(row: &QueryResult) -> String {
    (0..row.column_names().len())
        .map(|index| {
            row.try_get_by_index::<Option<String>>(index)
                .or_else(|_| {
                    row.try_get_by_index::<Option<Vec<u8>>>(index)
                        .map(|bytes| bytes.map(|b| String::from_utf8_lossy(&b).into_owned()))
                })
                .expect("decode a catalogue value")
                .unwrap_or_else(|| "-".to_owned())
        })
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The rows migrations write or move, whole. Left out are the ids and dates a
/// run makes up itself: they differ between two runs that did the same. A table
/// is read from the migration on that gave it the last of its columns here.
const ROWS: &[(&str, &[&str])] = &[
    ("pipeline_jobs", &["id", "status", "repo_id"]),
    (
        "sso_providers",
        &["name", "slug", "provider_type", "scopes", "enabled"],
    ),
    (
        "oci_tag",
        &[
            "oci_repository_id",
            "tag",
            "oci_manifest_id",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "audit_log",
        &[
            "user_id",
            "username",
            "action",
            "resource_type",
            "resource_id",
            "resource_name",
            "details",
            "created_at",
        ],
    ),
    (
        "attachments",
        &[
            "id",
            "uuid",
            "repo_id",
            "uploader_id",
            "issue_comment_id",
            "review_comment_id",
            "filename",
            "blob_key",
            "size",
            "created_at",
        ],
    ),
    (
        "issue_comments",
        &[
            "id",
            "issue_id",
            "author_id",
            "body",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "pr_reviews",
        &[
            "id",
            "pr_id",
            "repo_id",
            "reviewer_id",
            "action",
            "created_at",
        ],
    ),
    (
        "review_comments",
        &[
            "id",
            "review_id",
            "pr_id",
            "author_id",
            "path",
            "body",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "pipelines",
        &["id", "status", "concurrency_group", "concurrency_key"],
    ),
    (
        "pipeline_concurrency_locks",
        &["id", "repo_id", "group_name"],
    ),
];

/// Everything about the database an interrupted run must not change: its
/// schema, and the rows the migrations themselves write.
pub(super) async fn snapshot(db: &DatabaseConnection) -> Vec<String> {
    let backend = db.get_database_backend();
    let is_mariadb = match backend {
        DatabaseBackend::MySql => {
            let version = Statement::from_string(backend, "SELECT VERSION()");
            let row = db
                .query_one_raw(version)
                .await
                .expect("ask for the version");
            words(&row.expect("a version")).contains("MariaDB")
        }
        _ => false,
    };
    let mut lines = Vec::new();
    for query in catalogue(backend) {
        // MariaDB has no index over an expression, and no column to name one in.
        let query = match is_mariadb {
            true => query.replace(" EXPRESSION,", " NULL,"),
            false => (*query).to_owned(),
        };
        let rows = db
            .query_all_raw(Statement::from_string(backend, query.clone()))
            .await
            .unwrap_or_else(|error| panic!("`{query}`: {error}"));
        lines.extend(rows.iter().map(words));
    }
    let text = match backend {
        DatabaseBackend::MySql => "CHAR",
        _ => "TEXT",
    };
    for (table, columns) in ROWS {
        let name = format!(" {table} ");
        // A whole word: an index may carry the name of a column in its own.
        let has = |column: &&str| {
            lines.iter().any(|line| {
                line.contains(&name)
                    && line
                        .split(|c: char| c != '_' && !c.is_alphanumeric())
                        .any(|word| word == *column)
            })
        };
        if !columns.iter().all(has) {
            continue;
        }
        let columns = columns
            .iter()
            .map(|column| format!("CAST({column} AS {text})"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = db
            .query_all_raw(Statement::from_string(
                backend,
                format!("SELECT {columns} FROM {table}"),
            ))
            .await
            .unwrap_or_else(|error| panic!("read {table}: {error}"));
        lines.extend(
            rows.iter()
                .map(|row| format!("row {table}: {}", words(row))),
        );
    }
    lines.sort();
    lines
}

pub(super) fn difference(expected: &[String], actual: &[String]) -> String {
    let missing = expected.iter().filter(|line| !actual.contains(line));
    let extra = actual.iter().filter(|line| !expected.contains(line));
    let lines = missing
        .map(|line| format!("missing `{line}`"))
        .chain(extra.map(|line| format!("unexpected `{line}`")))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        "the same lines a different number of times".to_owned()
    } else {
        lines.join("; ")
    }
}

/// A SQLite database that was migrated with every commit still in its log.
struct MigratedLog {
    main: Vec<u8>,
    wal: Vec<u8>,
    /// The snapshot after each number of applied migrations.
    after: HashMap<usize, Vec<String>>,
    /// The same with the rows for the next migration in place.
    seeded: HashMap<usize, Vec<String>>,
}

/// Migrate a fresh file database one migration at a time, keeping the log.
async fn migrate_keeping_the_log<M: MigratorTrait>(directory: &Path) -> MigratedLog {
    let path = directory.join("whole.db");
    let db = open(&sqlite_url(&path)).await;
    db.execute_unprepared("PRAGMA wal_autocheckpoint = 0")
        .await
        .expect("turn automatic checkpoints off");
    let main = std::fs::read(&path).expect("read the database before migrating");

    let mut after = HashMap::new();
    let mut seeded = HashMap::new();
    for (index, name) in names().iter().enumerate() {
        seed_before(&db, name).await;
        if SEEDS.iter().any(|seed| seed.before == name) {
            seeded.insert(index, snapshot(&db).await);
        }
        M::up(&db, Some(1))
            .await
            .unwrap_or_else(|error| panic!("apply {name}: {error}"));
        after.insert(index + 1, snapshot(&db).await);
    }

    // Read while the connection is open: closing the last one checkpoints.
    let wal = std::fs::read(wal_path(&path)).expect("read the write-ahead log");
    assert_eq!(
        std::fs::read(&path).expect("read the database after migrating"),
        main,
        "something checkpointed the log, so it no longer holds every commit"
    );
    db.close().await.expect("close the migrated database");
    MigratedLog {
        main,
        wal,
        after,
        seeded,
    }
}

fn wal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// Call `visit` with the database file as it stood after every commit.
///
/// The format is <https://www.sqlite.org/fileformat2.html#the_write_ahead_log>:
/// a 32-byte header, then frames of a 24-byte header and one page. A frame that
/// ends a transaction carries the size of the database in pages.
fn crash_images(log: &MigratedLog) -> impl Iterator<Item = Vec<u8>> + '_ {
    let word = |at: usize| {
        u32::from_be_bytes(
            log.wal[at..at + 4]
                .try_into()
                .expect("four bytes make a word"),
        ) as usize
    };
    let page_size = word(8);
    let salts = &log.wal[16..24];
    let mut pages: BTreeMap<usize, &[u8]> = log
        .main
        .chunks(page_size)
        .enumerate()
        .map(|(index, page)| (index + 1, page))
        .collect();
    let mut at = 32;
    std::iter::from_fn(move || {
        while at + 24 + page_size <= log.wal.len() && &log.wal[at + 8..at + 16] == salts {
            let (page, size) = (word(at), word(at + 4));
            pages.insert(page, &log.wal[at + 24..at + 24 + page_size]);
            at += 24 + page_size;
            if size > 0 {
                let mut image = vec![0; size * page_size];
                for (number, bytes) in pages.range(1..=size) {
                    image[(number - 1) * page_size..number * page_size].copy_from_slice(bytes);
                }
                return Some(image);
            }
        }
        None
    })
}

pub(super) async fn applied(db: &DatabaseConnection) -> usize {
    Migrator::get_applied_migrations(db)
        .await
        .expect("read the ledger")
        .len()
}

/// Start again from every state a crash could have left, one migration far, and
/// compare the result with a run nobody interrupted.
///
/// With `whole`, the state itself has to be one the ledger describes: the
/// schema and the rows after the last migration it lists, and nothing of the
/// next one.
async fn assert_every_crash_can_start_again(directory: &Path, log: &MigratedLog, whole: bool) {
    let names = names();
    let path = directory.join("crashed.db");
    let mut broken = Vec::new();
    let mut commits = 0;
    for image in crash_images(log) {
        commits += 1;
        for leftover in ["-wal", "-shm"] {
            let mut name = path.as_os_str().to_owned();
            name.push(leftover);
            match std::fs::remove_file(PathBuf::from(name)) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("remove the previous {leftover}: {error}"),
            }
        }
        std::fs::write(&path, image).expect("write the crash image");

        let db = open(&sqlite_url(&path)).await;
        let done = applied(&db).await;
        // Nothing to compare with before the first migration.
        if let (true, Some(after)) = (whole, log.after.get(&done)) {
            let mut found = snapshot(&db).await;
            // A rebuild tries its pragmas out on tables of its own first, and
            // drops leftovers of them when it does.
            found.retain(|line| !line.starts_with("table _forgekeep_"));
            if found != *after && log.seeded.get(&done) != Some(&found) {
                broken.push(format!(
                    "commit {commits} holds more than the {done} migrations it lists: {}",
                    difference(log.seeded.get(&done).unwrap_or(after), &found)
                ));
            }
        }
        if let Some(next) = names.get(done) {
            seed_before(&db, next).await;
            match Migrator::up(&db, Some(1)).await {
                Err(error) => broken.push(format!("commit {commits}, {next}: {error}")),
                Ok(()) => {
                    let (expected, actual) = (&log.after[&(done + 1)], snapshot(&db).await);
                    if *expected != actual {
                        broken.push(format!(
                            "commit {commits}, {next} left another schema: {}",
                            difference(expected, &actual)
                        ));
                    }
                }
            }
        }
        db.close().await.expect("close the crash image");
    }
    assert!(
        commits >= names.len(),
        "{commits} commits for {} migrations: the log was not read to its end",
        names.len()
    );
    assert!(
        broken.is_empty(),
        "{} of the {commits} states a killed migration can leave do not start again:\n{}",
        broken.len(),
        broken
            .iter()
            .take(LISTED)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[tokio::test]
async fn sqlite_starts_again_from_every_commit_a_killed_migration_can_leave() {
    let directory = tempfile::tempdir().expect("create a test directory");
    let log = migrate_keeping_the_log::<Migrator>(directory.path()).await;
    assert_every_crash_can_start_again(directory.path(), &log, true).await;
}

/// Up to v0.4.6 a SQLite migration committed statement by statement. The
/// databases such a run left half-migrated are still out there, and upgrading
/// the server is how their owners will try to get out of it.
#[tokio::test]
async fn sqlite_heals_a_database_an_older_release_left_half_migrated() {
    let directory = tempfile::tempdir().expect("create a test directory");
    let log = migrate_keeping_the_log::<UpstreamRunner>(directory.path()).await;
    assert_every_crash_can_start_again(directory.path(), &log, false).await;
}

/// What the interrupted task unwinds with.
struct Interrupted;

/// Which statements have already been the last thing a run did.
#[derive(Default)]
struct Interruptions {
    after: HashMap<String, usize>,
    /// The statement the current run was stopped after.
    last: Option<String>,
    armed: bool,
}

/// Stops the migrating task right after the server has answered a statement.
///
/// sqlx reports a statement when its result has been read, on the thread that
/// sent it — so a subscriber that unwinds from the report leaves the migration
/// exactly there: this statement done, the next one never sent.
struct StopAfterEachStatement(Arc<Mutex<Interruptions>>);

#[derive(Default)]
struct Reported {
    summary: String,
    statement: String,
}

impl tracing::field::Visit for Reported {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        match field.name() {
            "summary" => self.summary = value.trim().to_owned(),
            "db.statement" => self.statement = value.trim().to_owned(),
            _ => {}
        }
    }

    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

impl Interruptions {
    /// Whether the run stops after `statement`. Once per statement, so the runs
    /// come to an end; a few times for an `INSERT`, whose text is the same for
    /// every row a migration seeds.
    fn stop_after(&mut self, statement: &str) -> bool {
        let verb = statement
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_uppercase();
        let limit = match verb.as_str() {
            "INSERT" => 4,
            "CREATE" | "ALTER" | "DROP" | "RENAME" | "UPDATE" | "DELETE" | "REPLACE"
            | "TRUNCATE" | "DO" => 1,
            _ => return false,
        };
        // The ledger belongs to the runner. Stopping after a migration's last
        // statement is what leaves its row unwritten.
        if !self.armed || statement.contains("seaql_migrations") {
            return false;
        }
        let stops = self.after.entry(statement.to_owned()).or_default();
        if *stops >= limit {
            return false;
        }
        *stops += 1;
        self.last = Some(statement.to_owned());
        self.armed = false;
        true
    }
}

impl tracing::Subscriber for StopAfterEachStatement {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == "sqlx::query"
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut reported = Reported::default();
        event.record(&mut reported);
        // The full text is only reported when the summary is not already it.
        let statement = if reported.statement.is_empty() {
            &reported.summary
        } else {
            &reported.statement
        };
        let stop = self
            .0
            .lock()
            .expect("the list of interruptions")
            .stop_after(statement);
        if stop {
            std::panic::resume_unwind(Box::new(Interrupted));
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// Apply the next migration, stopping the run after every statement that
/// changes something and starting it again. Answers how often it was stopped.
async fn up_one_with_interruptions(url: &str, next: &str) -> Result<usize, String> {
    let interruptions = Arc::new(Mutex::new(Interruptions::default()));
    let mut stopped = 0;
    loop {
        // A pool of its own each time, as every start has.
        let db = open(url).await;
        seed_before(&db, next).await;
        interruptions
            .lock()
            .expect("the list of interruptions")
            .armed = true;
        let run = {
            let _subscriber = tracing::subscriber::set_default(StopAfterEachStatement(Arc::clone(
                &interruptions,
            )));
            let db = db.clone();
            // The test runtime has one thread, so the task runs on this one and
            // reports to the subscriber above.
            tokio::spawn(async move { Migrator::up(&db, Some(1)).await }).await
        };
        // Waits for the server to forget the connection, and with it the locks
        // and the open transaction the run held.
        tokio::time::timeout(Duration::from_secs(30), db.close())
            .await
            .expect("the interrupted connection closes")
            .expect("close the pool");
        match run {
            Ok(Ok(())) => return Ok(stopped),
            Ok(Err(error)) => {
                let last = interruptions
                    .lock()
                    .expect("the list of interruptions")
                    .last
                    .take();
                return Err(match last {
                    Some(statement) => format!("{next}, stopped after `{statement}`: {error}"),
                    None => format!("{next} failed before anything stopped it: {error}"),
                });
            }
            Err(join) => {
                let payload = join.into_panic();
                if !payload.is::<Interrupted>() {
                    std::panic::resume_unwind(payload);
                }
                stopped += 1;
            }
        }
    }
}

pub(super) async fn tables(db: &DatabaseConnection) -> Vec<String> {
    let backend = db.get_database_backend();
    let query = match backend {
        DatabaseBackend::MySql => {
            "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE()"
        }
        DatabaseBackend::Postgres => {
            "SELECT tablename::text FROM pg_tables WHERE schemaname = 'public'"
        }
        DatabaseBackend::Sqlite => panic!("this test needs a server database"),
        _ => unreachable!("no other database is supported"),
    };
    db.query_all_raw(Statement::from_string(backend, query.to_owned()))
        .await
        .expect("list the tables")
        .iter()
        .map(words)
        .collect()
}

/// Empty the database this test was given for itself.
pub(super) async fn wipe(db: &DatabaseConnection) {
    let statements = match db.get_database_backend() {
        DatabaseBackend::MySql => {
            let tables = tables(db).await;
            if tables.is_empty() {
                return;
            }
            vec![
                "SET FOREIGN_KEY_CHECKS = 0".to_owned(),
                format!("DROP TABLE `{}`", tables.join("`, `")),
                "SET FOREIGN_KEY_CHECKS = 1".to_owned(),
            ]
        }
        _ => vec![
            "DROP SCHEMA public CASCADE".to_owned(),
            "CREATE SCHEMA public".to_owned(),
        ],
    };
    for statement in statements {
        db.execute_unprepared(&statement)
            .await
            .unwrap_or_else(|error| panic!("`{statement}`: {error}"));
    }
}

/// Migrate an empty database through `names` without interruption, calling
/// `visit` with the snapshot after each migration.
async fn migrate_through(
    db: &DatabaseConnection,
    names: &[String],
    mut visit: impl FnMut(Vec<String>),
) {
    for name in names {
        seed_before(db, name).await;
        Migrator::up(db, Some(1))
            .await
            .unwrap_or_else(|error| panic!("apply {name}: {error}"));
        visit(snapshot(db).await);
    }
}

/// How many transactions and savepoints wrote what `table` has on PostgreSQL.
async fn writers_of(db: &DatabaseConnection, table: &str) -> i64 {
    db.query_one_raw(Statement::from_string(
        DatabaseBackend::Postgres,
        format!("SELECT COUNT(DISTINCT xmin::text) FROM {table}"),
    ))
    .await
    .expect("read who wrote the rows")
    .expect("a count")
    .try_get_by_index(0)
    .expect("a number")
}

/// PostgreSQL keeps nothing of a run that failed, however many of its migrations
/// went through before that: an older server still opens the database. The same
/// goes for a run that takes migrations back. Neither has a savepoint for each
/// migration: a row written after one has a transaction id of its own.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL: an empty PostgreSQL database for this test alone"]
async fn postgresql_keeps_nothing_of_a_failed_run() {
    let url = std::env::var("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL must be set");
    let db = open(&url).await;
    // MySQL commits every change of the schema by itself.
    assert_eq!(db.get_database_backend(), DatabaseBackend::Postgres);
    assert_eq!(
        tables(&db).await,
        Vec::<String>::new(),
        "this test drops every table of its database and only starts on an empty one"
    );
    let released = names().len() - 5;
    Migrator::up(&db, Some(released as u32))
        .await
        .expect("the schema of an older release");
    assert_eq!(writers_of(&db, "seaql_migrations").await, 1);
    let before = snapshot(&db).await;

    // The last migration is refused after the four before it went through.
    for statement in [
        "CREATE FUNCTION refuse_the_last() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$"
            .to_owned(),
        format!(
            "CREATE TRIGGER refuse_the_last BEFORE INSERT ON seaql_migrations FOR EACH ROW \
             WHEN (NEW.version = '{}') EXECUTE FUNCTION refuse_the_last()",
            names().last().expect("a migration")
        ),
    ] {
        db.execute_unprepared(&statement)
            .await
            .expect("stand in the way");
    }
    let error = Migrator::up(&db, None)
        .await
        .expect_err("the last migration is refused");
    assert!(error.to_string().contains("refused by the test"), "{error}");
    assert_eq!(
        applied(&db).await,
        released,
        "migrations of a failed run stay"
    );

    db.execute_unprepared("DROP FUNCTION refuse_the_last() CASCADE")
        .await
        .expect("step aside");
    assert_eq!(snapshot(&db).await, before);
    Migrator::up(&db, None).await.expect("the next start");
    assert_eq!(applied(&db).await, names().len());

    // Taking the third back is refused after the two before it went through.
    let migrated = snapshot(&db).await;
    for statement in [
        "CREATE FUNCTION refuse_the_third() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$"
            .to_owned(),
        format!(
            "CREATE TRIGGER refuse_the_third BEFORE DELETE ON seaql_migrations FOR EACH ROW \
             WHEN (OLD.version = '{}') EXECUTE FUNCTION refuse_the_third()",
            names()[names().len() - 3]
        ),
    ] {
        db.execute_unprepared(&statement)
            .await
            .expect("stand in the way");
    }
    let error = Migrator::down(&db, Some(3))
        .await
        .expect_err("the third is refused");
    assert!(error.to_string().contains("refused by the test"), "{error}");
    assert_eq!(
        applied(&db).await,
        names().len(),
        "a failed run took migrations back"
    );
    db.execute_unprepared("DROP FUNCTION refuse_the_third() CASCADE")
        .await
        .expect("step aside");
    assert_eq!(snapshot(&db).await, migrated);
    for statement in [
        "CREATE TABLE taken_back (version text)",
        "CREATE FUNCTION note_taken_back() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN INSERT INTO taken_back VALUES (OLD.version); RETURN OLD; END $$",
        "CREATE TRIGGER note_taken_back BEFORE DELETE ON seaql_migrations FOR EACH ROW \
         EXECUTE FUNCTION note_taken_back()",
    ] {
        db.execute_unprepared(statement).await.expect("take notes");
    }
    Migrator::down(&db, Some(3)).await.expect("take three back");
    assert_eq!(applied(&db).await, names().len() - 3);
    assert_eq!(writers_of(&db, "taken_back").await, 1);
    db.execute_unprepared("DROP FUNCTION note_taken_back() CASCADE")
        .await
        .expect("stop taking notes");
    wipe(&db).await;
}

/// Every migration, stopped after every statement, on a real server.
///
/// It drops everything in the database it is given, so it reads a variable no
/// other test does and refuses a database that is not empty.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL: an empty PostgreSQL or MySQL database for this test alone"]
async fn a_server_database_finishes_every_migration_stopped_after_any_statement() {
    let url = std::env::var("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_INTERRUPTED_DATABASE_URL must be set");
    let names = names();
    let db = open(&url).await;
    assert_eq!(
        tables(&db).await,
        Vec::<String>::new(),
        "this test drops every table of its database and only starts on an empty one"
    );

    let mut expected = Vec::new();
    migrate_through(&db, &names, |schema| expected.push(schema)).await;
    wipe(&db).await;

    let mut broken = Vec::new();
    let mut stopped = 0;
    for (index, name) in names.iter().enumerate() {
        let failure = match up_one_with_interruptions(&url, name).await {
            Err(failure) => Some(failure),
            Ok(times) => {
                stopped += times;
                let actual = snapshot(&db).await;
                (expected[index] != actual).then(|| {
                    format!(
                        "{name} left another schema: {}",
                        difference(&expected[index], &actual)
                    )
                })
            }
        };
        if let Some(failure) = failure {
            broken.push(failure);
            if broken.len() == SERVER_FAILURES {
                break;
            }
            // Judge the next migration on the schema it expects.
            wipe(&db).await;
            migrate_through(&db, &names[..=index], drop).await;
        }
    }
    wipe(&db).await;
    assert!(
        broken.is_empty(),
        "{}{} migrations do not survive being stopped and started again:\n{}",
        broken.len(),
        if broken.len() == SERVER_FAILURES {
            " or more"
        } else {
            ""
        },
        broken.join("\n")
    );
    // Fewer means the reports never reached the subscriber and nothing was
    // interrupted at all.
    assert!(
        stopped > names.len(),
        "{} migrations were stopped {stopped} times",
        names.len()
    );
}
