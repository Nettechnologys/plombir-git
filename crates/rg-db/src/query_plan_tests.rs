//! What the database does with the statements the hot paths send
//! (card_f2ca9c2005f2, card_6eba06ebef97).
//!
//! A missing index is invisible to every functional test: the answer is the
//! same, only slower, and only once a table has grown. These tests read the
//! plan instead. Each one explains the selection the server itself builds —
//! the ops expose it as a `pub(crate)` builder for that reason — against the
//! schema the migrations produce, so a reordered `ORDER BY`, a new filter or a
//! dropped index turns red here rather than in production.
//!
//! The foreign-key check covers what no listing names: deleting a parent row
//! looks up its children by the referencing column, and without an index that
//! is a full scan of the child table per deleted parent.

use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseBackend, DatabaseConnection, EntityTrait,
    QuerySelect, QueryTrait, Statement,
};

use crate::entities::user;
use crate::ops::{
    agent_run_ops, ci_log_retention_ops, issue_ops, notification_ops, pipeline_ops,
    pull_request_ops, release_ops, repo_ops, repo_star_ops, user_ops, webhook_ops,
};

async fn migrated() -> DatabaseConnection {
    let mut options = ConnectOptions::new("sqlite::memory:");
    options.max_connections(1);
    let db = Database::connect(options)
        .await
        .expect("connect to in-memory db");
    crate::run_migrations(&db).await.expect("run migrations");
    db
}

/// The `detail` lines of `EXPLAIN QUERY PLAN` for `query`, in plan order.
async fn plan<Q: QueryTrait>(db: &DatabaseConnection, query: Q) -> Vec<String> {
    let statement = query.build(DatabaseBackend::Sqlite);
    let explain = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        format!("EXPLAIN QUERY PLAN {}", statement.sql),
        statement.values.map(|values| values.0).unwrap_or_default(),
    );
    db.query_all_raw(explain)
        .await
        .expect("explain query plan")
        .iter()
        .map(|row| row.try_get::<String>("", "detail").expect("plan detail"))
        .collect()
}

/// A page is read off an index in order: no step sorts, and none walks the
/// whole table.
fn assert_ordered_by_index(what: &str, plan: &[String], index: &str) {
    assert!(
        !plan.iter().any(|step| step.contains("TEMP B-TREE")),
        "{what}: the engine sorts every matching row to return one page — {plan:#?}"
    );
    assert!(
        !plan
            .iter()
            .any(|step| step.starts_with("SCAN ") && !step.contains(" INDEX ")),
        "{what}: the engine scans the whole table — {plan:#?}"
    );
    assert!(
        plan.iter().any(|step| step.contains(index)),
        "{what}: expected the plan to use `{index}` — {plan:#?}"
    );
}

#[tokio::test]
async fn paginated_listings_read_their_page_off_an_index() {
    let db = migrated().await;

    let cases = [
        (
            "issues, one state",
            plan(&db, issue_ops::page_query(1, Some("open"), None).limit(20)).await,
            "idx_issues_repo_state_created",
        ),
        (
            "issues, every state",
            plan(&db, issue_ops::page_query(1, None, None).limit(20)).await,
            "idx_issues_repo_created",
        ),
        (
            "pull requests, one state",
            plan(
                &db,
                pull_request_ops::page_query(1, Some("open"), None).limit(20),
            )
            .await,
            "idx_pull_requests_repo_state_created",
        ),
        (
            "pull requests, every state",
            plan(&db, pull_request_ops::page_query(1, None, None).limit(20)).await,
            "idx_pull_requests_repo_created",
        ),
        (
            "pipelines",
            plan(&db, pipeline_ops::pipelines_page_query(1).limit(20)).await,
            "idx_pipelines_repo_created",
        ),
        (
            "notifications, all",
            plan(&db, notification_ops::page_query(1, false).limit(20)).await,
            "idx_notifications_user_created",
        ),
        (
            "notifications, unread",
            plan(&db, notification_ops::page_query(1, true).limit(20)).await,
            "idx_notifications_user_read_created",
        ),
        (
            "explore (anonymous)",
            plan(&db, repo_ops::public_page_query().limit(20)).await,
            "idx_repositories_public_updated",
        ),
        (
            "webhook deliveries",
            plan(&db, webhook_ops::deliveries_query(1)).await,
            "idx_webhook_deliveries_webhook_created",
        ),
        (
            "releases",
            plan(&db, release_ops::page_query(1, false).limit(20)).await,
            "idx_releases_repo_created",
        ),
        (
            "stargazers",
            plan(
                &db,
                repo_star_ops::stargazers_query(1)
                    .find_also_related(user::Entity)
                    .limit(20),
            )
            .await,
            "idx_repo_stars_repo_created",
        ),
    ];

    for (what, plan, index) in &cases {
        assert_ordered_by_index(what, plan, index);
    }
}

/// card_52a7ff1102ac: lookups for a handful of rows that read every row of their
/// table, or of their repository. The statements are the ones the server sends,
/// taken off the connection.
#[tokio::test]
async fn lookups_of_a_few_rows_read_only_those() {
    use std::sync::{Arc, Mutex};

    let mut db = migrated().await;
    let sent: Arc<Mutex<Vec<Statement>>> = Arc::default();
    let sink = Arc::clone(&sent);
    db.set_metric_callback(move |info| sink.lock().unwrap().push(info.statement.clone()));

    agent_run_ops::write_ref_prefixes(&db, 1)
        .await
        .expect("list the ref prefixes of a repository's runs");
    agent_run_ops::active_runs(&db)
        .await
        .expect("list the active runs");
    user_ops::list_user_retirements(&db)
        .await
        .expect("list the accounts being deleted");
    let sent = std::mem::take(&mut *sent.lock().unwrap());

    let indexes = [
        "idx_agent_runs_repository_prefix",
        "idx_agent_runs_active",
        "idx_users_retired",
    ];
    assert_eq!(sent.len(), indexes.len(), "one statement each: {sent:?}");
    for (statement, index) in sent.into_iter().zip(indexes) {
        let what = statement.sql.clone();
        let plan: Vec<String> = db
            .query_all_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                format!("EXPLAIN QUERY PLAN {}", statement.sql),
                statement.values.map(|values| values.0).unwrap_or_default(),
            ))
            .await
            .expect("explain query plan")
            .iter()
            .map(|row| row.try_get::<String>("", "detail").expect("plan detail"))
            .collect();
        assert_ordered_by_index(&what, &plan, index);
    }
}

/// An older runner's poll asks which waiting jobs are agent runs'. The answer
/// takes the waiting jobs and the pipeline of each, and nothing of their stages'
/// order or of who else is in line.
#[tokio::test]
async fn an_older_runners_poll_reads_the_pending_jobs_and_their_pipelines() {
    let db = migrated().await;
    let plan = plan(&db, pipeline_ops::pending_agent_jobs_query(1)).await;
    assert_ordered_by_index("agent jobs", &plan, "idx_pipeline_jobs_repo_status");
    assert_eq!(plan.len(), 3, "one step for each table — {plan:#?}");
}

/// The runner poll runs every three seconds per runner. It must start from the
/// pending jobs, not from the repository's pipelines — those grow with every
/// push for as long as the repository exists.
#[tokio::test]
async fn runner_poll_starts_from_the_pending_jobs() {
    let db = migrated().await;
    for query in [
        pipeline_ops::pending_jobs_page_query(1, None, 0, 50),
        pipeline_ops::active_pending_jobs_query(1),
    ] {
        let plan = plan(&db, query).await;

        let first = plan.first().expect("a plan has at least one step");
        assert!(
            first.contains("pipeline_jobs"),
            "the poll does not start from the pending jobs — {plan:#?}"
        );
        assert_ordered_by_index("runner poll", &plan, "idx_pipeline_jobs_repo_status");
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_runner_job_stops_group")),
            "the poll reads every job ever left to stop — {plan:#?}"
        );
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_pipeline_job_turns_group")),
            "the poll reads every job that ever joined a group — {plan:#?}"
        );
    }
}

/// The pass over old logs reads the jobs of one repository that are due, in the
/// order they ended, and none of those it has dealt with before.
#[tokio::test]
async fn old_logs_are_found_by_an_index() {
    let db = migrated().await;
    let now = chrono::Utc::now().naive_utc();
    let after = ci_log_retention_ops::DueLog {
        id: 7,
        finished_at: now,
    };
    for after in [None, Some(after)] {
        let query = ci_log_retention_ops::due_logs_query(1, now, after, 100);
        let plan = plan(&db, query).await;
        assert_ordered_by_index("old logs", &plan, "idx_pipeline_jobs_repo_log_end");
        let first = plan.first().expect("a plan has at least one step");
        assert!(
            first.contains("repo_id=? AND log_removed_at=? AND finished_at"),
            "{plan:#?}"
        );
    }
}

/// Every foreign-key column is the leading column of some index, so deleting
/// the parent — and any lookup by the parent — does not scan the child table.
#[tokio::test]
async fn every_foreign_key_column_leads_an_index() {
    let db = migrated().await;

    let tables: Vec<String> = db
        .query_all_raw(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' ORDER BY name",
        ))
        .await
        .expect("list tables")
        .iter()
        .map(|row| row.try_get::<String>("", "name").expect("table name"))
        .collect();

    let mut unindexed = Vec::new();
    for table in &tables {
        let leading: Vec<String> = db
            .query_all_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                format!(
                    "SELECT ii.name AS name FROM pragma_index_list('{table}') AS il \
                     JOIN pragma_index_info(il.name) AS ii ON ii.seqno = 0 \
                     UNION SELECT name FROM pragma_table_info('{table}') WHERE pk = 1"
                ),
            ))
            .await
            .expect("list leading index columns")
            .iter()
            .map(|row| row.try_get::<String>("", "name").expect("column name"))
            .collect();

        for row in db
            .query_all_raw(Statement::from_string(
                DatabaseBackend::Sqlite,
                format!("SELECT \"from\" AS col, \"table\" AS parent FROM pragma_foreign_key_list('{table}')"),
            ))
            .await
            .expect("list foreign keys")
        {
            let column: String = row.try_get("", "col").expect("fk column");
            let parent: String = row.try_get("", "parent").expect("fk parent");
            if !leading.contains(&column) {
                unindexed.push(format!("{table}.{column} -> {parent}"));
            }
        }
    }

    assert!(
        unindexed.is_empty(),
        "foreign-key columns that lead no index; deleting the parent scans the \
         child table once per row — {unindexed:#?}"
    );
}

/// Repository deletion inventories a repository's CI jobs and package files
/// through the ownership chain. Those walks used to carry each level's ids to
/// the next as bound `IN (?, ?, …)` parameters, so a repository with a long
/// history outgrew PostgreSQL's 65 535-parameter ceiling and could not be
/// deleted at all (card_f25c98fdf3ee). Each walk is now one statement that
/// binds the repository id and nothing else, however long the history is.
#[tokio::test]
async fn repository_inventory_walks_bind_one_value_however_long_the_history() {
    use std::sync::{Arc, Mutex};

    let mut db = migrated().await;
    // A real chain, so a walk that carried ids from level to level would have
    // something to carry: two pipelines, a stage each, two jobs each.
    let now = chrono::Utc::now();
    let owner = crate::ops::user_ops::create_user(&db, "walker", "walker@example.test", "", "")
        .await
        .expect("create owner");
    let repo = repo_ops::create(
        &db,
        crate::entities::repository::ActiveModel {
            owner_id: sea_orm::Set(owner.id),
            name: sea_orm::Set("history".to_string()),
            is_private: sea_orm::Set(false),
            default_branch: sea_orm::Set("main".to_string()),
            stars_count: sea_orm::Set(0),
            forks_count: sea_orm::Set(0),
            created_at: sea_orm::Set(now),
            updated_at: sea_orm::Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create repository");
    let mut expected_jobs = Vec::new();
    for run in 0..2 {
        let pipeline = pipeline_ops::create_pipeline(
            &db,
            repo.id,
            &format!("{run:040}"),
            "main",
            "push",
            None,
        )
        .await
        .expect("create pipeline");
        let stage = pipeline_ops::create_stage(&db, pipeline.id, "test", 0)
            .await
            .expect("create stage");
        for job in 0..2 {
            expected_jobs.push(
                pipeline_ops::create_job(
                    &db,
                    stage.id,
                    &format!("job-{job}"),
                    "true",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    false,
                    None,
                    None,
                    None,
                )
                .await
                .expect("create job")
                .id,
            );
        }
    }

    // And one package file down the registry → package → version chain.
    use sea_orm::{ActiveModelTrait, Set};
    let registry = crate::entities::package_registry::ActiveModel {
        repo_id: Set(repo.id),
        package_type: Set("npm".to_string()),
        enabled: Set(true),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("create registry");
    let package = crate::entities::package::ActiveModel {
        package_registry_id: Set(registry.id),
        owner_id: Set(owner.id),
        name: Set("walked".to_string()),
        protocol_name_key: Set(Some("walked".to_string())),
        is_public: Set(true),
        download_count: Set(0),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("create package");
    let version = crate::entities::package_version::ActiveModel {
        package_id: Set(package.id),
        version: Set("1.0.0".to_string()),
        protocol_variant_key: Set(String::new()),
        size: Set(1),
        is_yanked: Set(false),
        download_count: Set(0),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("create version");
    crate::entities::package_file::ActiveModel {
        version_id: Set(version.id),
        filename: Set("walked-1.0.0.tgz".to_string()),
        size: Set(1),
        storage_path: Set("packages/walker/history/walked-1.0.0.tgz".to_string()),
        created_at: Set(now),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("create package file");

    let seen: Arc<Mutex<Vec<usize>>> = Arc::default();
    let sink = Arc::clone(&seen);
    db.set_metric_callback(move |info| {
        let values = info
            .statement
            .values
            .as_ref()
            .map_or(0, |values| values.0.len());
        sink.lock().unwrap().push(values);
    });

    let mut jobs = pipeline_ops::list_job_ids_by_repo(&db, repo.id)
        .await
        .expect("list job ids");
    jobs.sort_unstable();
    assert_eq!(jobs, expected_jobs, "the walk must still find every job");
    assert_eq!(
        std::mem::take(&mut *seen.lock().unwrap()),
        vec![1],
        "the CI inventory must be one statement binding only the repository id"
    );

    let paths = crate::ops::package_file_ops::list_storage_paths_by_repo(&db, repo.id)
        .await
        .expect("list package storage paths");
    assert_eq!(
        paths,
        vec!["packages/walker/history/walked-1.0.0.tgz".to_string()]
    );
    assert_eq!(
        std::mem::take(&mut *seen.lock().unwrap()),
        vec![1],
        "the package inventory must be one statement binding only the repository id"
    );
}

/// How the server reads the first table of `statement`: access type, index and
/// how much of it. The whole plan is printed.
async fn server_plan(db: &DatabaseConnection, what: &str, statement: Statement) -> Vec<String> {
    use sea_orm::sqlx::{raw_sql, AssertSqlSafe, Row as _};

    println!("{what}: {statement}");
    if statement.db_backend != DatabaseBackend::MySql {
        let explain = Statement::from_string(
            statement.db_backend,
            format!("EXPLAIN (COSTS OFF) {statement}"),
        );
        let rows = db
            .query_all_raw(explain)
            .await
            .expect("explain a statement");
        let plan = rows.iter().map(|row| row.try_get("", "QUERY PLAN"));
        let plan: Vec<String> = plan.collect::<Result<_, _>>().expect("a line of the plan");
        println!("    {}", plan.join("\n    "));
        return plan;
    }
    // Not prepared: MySQL names other columns when it prepares an `EXPLAIN` than
    // when it runs one, and sqlx goes by the first.
    let rows = raw_sql(AssertSqlSafe(format!(
        "EXPLAIN FORMAT=TRADITIONAL {statement}"
    )))
    .fetch_all(db.get_mysql_connection_pool())
    .await
    .expect("explain a statement");
    let explained = |row: usize, column: &str| -> String {
        rows[row]
            .try_get_unchecked::<Option<String>, _>(column)
            .expect("a column of EXPLAIN")
            .unwrap_or_else(|| "NULL".into())
    };
    for row in 0..rows.len() {
        for column in ["type", "possible_keys", "key", "key_len", "ref", "Extra"] {
            println!("    {column}: {}", explained(row, column));
        }
    }
    ["type", "key", "key_len"]
        .map(|column| explained(0, column))
        .to_vec()
}

/// Comparing a name byte for byte must not cost the index that finds it
/// (card_68c0134891d0). Each query is explained as the server sends it and as it
/// was before, with the comparison of the column alone.
#[tokio::test]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at a disposable server database"]
async fn an_exact_name_is_found_through_the_same_index_on_a_server_database() {
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must be set");
    let db = crate::connect_with_pool(&url, crate::TEST_CONNECT_TIMEOUT_SECS, 60, 2)
        .await
        .expect("connect to the disposable server database");
    crate::run_migrations(&db).await.expect("run migrations");
    let backend = db.get_database_backend();

    // MySQL answers for a row that is not there without choosing an index.
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("plan{}", &suffix[..10]);
    let user = user_ops::create_user(&db, &name, &format!("{name}@example.com"), "", "Plan")
        .await
        .expect("create user");
    let now = chrono::Utc::now();
    let repository = |name: String| {
        repo_ops::create(
            &db,
            crate::entities::repository::ActiveModel {
                owner_id: sea_orm::Set(user.id),
                name: sea_orm::Set(name),
                is_private: sea_orm::Set(false),
                default_branch: sea_orm::Set("main".to_string()),
                stars_count: sea_orm::Set(0),
                forks_count: sea_orm::Set(0),
                created_at: sea_orm::Set(now),
                updated_at: sea_orm::Set(now),
                ..Default::default()
            },
        )
    };
    let repo = repository(name.clone())
        .await
        .expect("create repository")
        .id;
    let busy = repository(format!("{name}-busy"))
        .await
        .expect("create the other repository")
        .id;
    let (tag, branch, ref_name) = ("v\u{e9}", "\u{e9}tude", "refs/heads/\u{e9}tude");
    release_ops::create(
        &db,
        crate::entities::release::ActiveModel {
            repo_id: sea_orm::Set(repo),
            tag_name: sea_orm::Set(tag.to_string()),
            target_commitish: sea_orm::Set("main".to_string()),
            title: sea_orm::Set(tag.to_string()),
            is_draft: sea_orm::Set(false),
            is_prerelease: sea_orm::Set(false),
            author_id: sea_orm::Set(Some(user.id)),
            created_at: sea_orm::Set(now),
            updated_at: sea_orm::Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("create release");
    let pull_request = |repo: i64, number: i64| crate::entities::pull_request::ActiveModel {
        repo_id: sea_orm::Set(repo),
        number: sea_orm::Set(number),
        title: sea_orm::Set("plan".to_string()),
        state: sea_orm::Set("open".to_string()),
        is_draft: sea_orm::Set(false),
        auto_merge_enabled: sea_orm::Set(false),
        author_id: sea_orm::Set(user.id),
        head_branch: sea_orm::Set(branch.to_string()),
        base_branch: sea_orm::Set("main".to_string()),
        created_at: sea_orm::Set(now),
        updated_at: sea_orm::Set(now),
        ..Default::default()
    };
    pull_request_ops::create(&db, pull_request(repo, 1))
        .await
        .expect("create pull request");
    pipeline_ops::create_pipeline(&db, repo, &"5".repeat(40), ref_name, "push", None)
        .await
        .expect("create pipeline");
    // A table of a few rows is read whole whatever indexes it has, so another
    // repository fills them, and the server counts the rows again.
    crate::entities::pull_request::Entity::insert_many(
        (1..=300).map(|number| pull_request(busy, number)),
    )
    .exec(&db)
    .await
    .expect("fill the pull requests");
    for _ in 0..150 {
        pipeline_ops::create_pipeline(&db, busy, &"6".repeat(40), ref_name, "push", None)
            .await
            .expect("fill the pipelines");
    }
    // Other tests share the database: nothing of this waits for a runner.
    db.execute_unprepared(&format!(
        "UPDATE pipelines SET status = 'success' WHERE repo_id = {busy}"
    ))
    .await
    .expect("finish the pipelines");
    for table in ["releases", "pull_requests", "pipelines"] {
        let analyze = match backend {
            DatabaseBackend::MySql => format!("ANALYZE TABLE {table}"),
            _ => format!("ANALYZE {table}"),
        };
        db.execute_unprepared(&analyze)
            .await
            .expect("count the rows");
    }

    // For any other database `exact::eq` is the comparison of the column alone.
    let plain = DatabaseBackend::Sqlite;
    let news = || {
        use sea_orm::{EntityTrait, QueryFilter};
        crate::entities::pull_request::Entity::find()
            .filter(pull_request_ops::head_or_base_repository_condition(repo))
            .build(backend)
    };
    for (what, exact, before) in [
        (
            "the release of a tag",
            release_ops::by_tag_query(backend, repo, tag).build(backend),
            release_ops::by_tag_query(plain, repo, tag).build(backend),
        ),
        (
            "the open pull requests of a branch",
            pull_request_ops::open_with_head_query(backend, repo, branch).build(backend),
            pull_request_ops::open_with_head_query(plain, repo, branch).build(backend),
        ),
        (
            "the pull requests a commit of a repository is news for",
            news(),
            news(),
        ),
        (
            "the active pipelines of a ref",
            pipeline_ops::active_on_ref_query(backend, repo, ref_name).build(backend),
            pipeline_ops::active_on_ref_query(plain, repo, ref_name).build(backend),
        ),
    ] {
        let exact = server_plan(&db, what, exact).await;
        let before = server_plan(&db, &format!("{what}, before"), before).await;
        if backend == DatabaseBackend::MySql {
            // The index over the bytes of a name serves only the comparison of
            // them, so the plan may be better than before, and never worse.
            let used = |plan: &[String]| plan[2].parse::<u32>().unwrap_or(0);
            assert!(
                used(&exact) >= used(&before),
                "{what}: less of an index is used: {exact:?}, before: {before:?}"
            );
        } else {
            assert_eq!(exact, before, "{what}: another way to the rows");
        }
        if backend == DatabaseBackend::MySql {
            // `ref_or_null` names an index and reads every row that has no value
            // in it, here nearly all pull requests of the server.
            assert!(
                exact[1] != "NULL" && exact[0] != "ref_or_null",
                "{what}: the whole table is read: {exact:?}"
            );
        }
    }
}
