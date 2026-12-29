//! Milestone counts (single-query proof) and milestone-filtered list queries
//! across SQLite, PostgreSQL, and MySQL, plus EXPLAIN plan inspection on
//! server databases (card_ef39a9fb4ca4).

use std::sync::{Arc, Mutex};

use chrono::Utc;
use sea_orm::ActiveValue::{NotSet, Set};
use sea_orm::{
    ActiveModelTrait, ConnectOptions, ConnectionTrait, Database, DatabaseBackend,
    DatabaseConnection, Statement,
};

use rg_db::entities::{issue, issue_label, label, milestone, pull_request, repository};
use rg_db::ops::{issue_label_ops, issue_ops, milestone_ops, pull_request_ops, user_ops};

async fn open_test_db() -> (DatabaseConnection, bool) {
    if let Ok(url) = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL") {
        let mut opt = ConnectOptions::new(url);
        opt.max_connections(4);
        let db = Database::connect(opt)
            .await
            .expect("connect to PLOMBIR_GIT_TEST_DATABASE_URL");
        rg_db::run_migrations(&db).await.expect("run migrations");
        return (db, true);
    }
    let mut opt = ConnectOptions::new("sqlite::memory:");
    opt.max_connections(1);
    let db = Database::connect(opt)
        .await
        .expect("connect to sqlite::memory:");
    rg_db::run_migrations(&db).await.expect("run migrations");
    (db, false)
}

async fn explain_lines(db: &DatabaseConnection, stmt: Statement) -> Vec<String> {
    let backend = db.get_database_backend();
    let explain_sql = match backend {
        DatabaseBackend::Sqlite => format!("EXPLAIN QUERY PLAN {}", stmt.sql),
        DatabaseBackend::Postgres => format!("EXPLAIN (ANALYZE, FORMAT TEXT) {}", stmt.sql),
        DatabaseBackend::MySql => format!("EXPLAIN {}", stmt.sql),
    };
    let explain = Statement::from_sql_and_values(
        backend,
        explain_sql,
        stmt.values.map(|v| v.0).unwrap_or_default(),
    );
    let rows = db.query_all(explain).await.expect("run EXPLAIN");
    rows.iter()
        .map(|row| match backend {
            DatabaseBackend::Sqlite => row.try_get::<String>("", "detail").unwrap_or_default(),
            DatabaseBackend::Postgres => row.try_get_by_index::<String>(0).unwrap_or_default(),
            DatabaseBackend::MySql => {
                let table = row.try_get::<Option<String>>("", "table").ok().flatten().unwrap_or_default();
                let access_type = row.try_get::<Option<String>>("", "type").ok().flatten().unwrap_or_default();
                let possible = row.try_get::<Option<String>>("", "possible_keys").ok().flatten().unwrap_or_default();
                let key = row.try_get::<Option<String>>("", "key").ok().flatten().unwrap_or_default();
                let rows_est = row.try_get::<Option<i64>>("", "rows").ok().flatten().unwrap_or_default();
                let extra = row.try_get::<Option<String>>("", "Extra").ok().flatten().unwrap_or_default();
                format!("table={table} type={access_type} key={key} possible={possible} rows={rows_est} extra={extra}")
            }
        })
        .collect()
}

/// Proves that:
/// 1. `milestone_ops::counts_by_milestone_ids` issues ONE SQL statement for 5 milestones.
/// 2. Counts and `milestone_id`-filtered listings (plain, state-filtered, label-filtered,
///    and PRs) return exact totals and pages on SQLite, PostgreSQL, and MySQL.
/// 3. On PostgreSQL/MySQL, seeds a realistic distribution, runs `ANALYZE`, and prints
///    the `EXPLAIN` plans for inspection.
#[tokio::test]
async fn milestone_counts_single_query_and_plans_across_backends() {
    let (mut db, is_server) = open_test_db().await;
    let backend = db.get_database_backend();
    let suffix = Utc::now().timestamp_nanos_opt().unwrap_or(1);

    let owner = user_ops::create_user(
        &db,
        &format!("msplan-{suffix}"),
        &format!("msplan-{suffix}@example.test"),
        "",
        "MS Plan",
    )
    .await
    .expect("create owner");

    let now = Utc::now();
    let repo = repository::ActiveModel {
        id: NotSet,
        owner_id: Set(owner.id),
        name: Set(format!("repo-{suffix}")),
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
    }
    .insert(&db)
    .await
    .expect("create repo");

    let other_repo = repository::ActiveModel {
        id: NotSet,
        owner_id: Set(owner.id),
        name: Set(format!("other-{suffix}")),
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
    }
    .insert(&db)
    .await
    .expect("create other repo");

    let mut ms_ids = Vec::new();
    for i in 0..5 {
        let m = milestone::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            title: Set(format!("v1.{i}")),
            description: Set(None),
            state: Set("open".to_string()),
            due_date: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&db)
        .await
        .expect("create milestone");
        ms_ids.push(m.id);
    }
    let foreign_ms = milestone::ActiveModel {
        id: NotSet,
        repo_id: Set(other_repo.id),
        title: Set("foreign".to_string()),
        description: Set(None),
        state: Set("open".to_string()),
        due_date: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&db)
    .await
    .expect("create foreign milestone");

    let bug_label = label::ActiveModel {
        id: NotSet,
        repo_id: Set(repo.id),
        name: Set("bug".to_string()),
        color: Set("#ff0000".to_string()),
        description: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&db)
    .await
    .expect("create label");

    // Seed rows: target milestone ms_ids[0] gets 4 open issues, 2 closed issues,
    // 2 open PRs, 1 merging PR, 1 closed PR, 2 merged PRs => open=7, closed=5.
    // On server DBs seed extra background rows so the planner sees realistic selectivity.
    let background_rows: i64 = if is_server { 400 } else { 20 };
    let mut issue_num = 1_i64;
    let mut pr_num = 1_i64;

    for idx in 0..6 {
        let state = if idx < 4 { "open" } else { "closed" };
        let created_at = now + chrono::Duration::seconds(issue_num);
        let row = issue::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            number: Set(issue_num),
            title: Set(format!("m0 issue {idx}")),
            body: Set(None),
            state: Set(state.to_string()),
            author_id: Set(owner.id),
            assignee_id: Set(None),
            milestone_id: Set(Some(ms_ids[0])),
            created_at: Set(created_at),
            updated_at: Set(created_at),
            closed_at: Set(None),
            deleted_at: Set(None),
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
            closed_by_pull_id: NotSet,
        }
        .insert(&db)
        .await
        .expect("insert issue");
        if idx < 3 {
            issue_label::ActiveModel {
                id: NotSet,
                issue_id: Set(row.id),
                label_id: Set(bug_label.id),
                created_at: Set(now),
            }
            .insert(&db)
            .await
            .expect("insert issue_label");
        }
        issue_num += 1;
    }

    for (idx, state) in ["open", "open", "merging", "closed", "merged", "merged"]
        .iter()
        .enumerate()
    {
        let created_at = now + chrono::Duration::seconds(pr_num);
        pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            number: Set(pr_num),
            title: Set(format!("m0 pr {idx}")),
            body: Set(None),
            state: Set((*state).to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(owner.id),
            reviewer_id: Set(None),
            head_branch: Set(format!("b-{pr_num}")),
            base_branch: Set("main".to_string()),
            head_sha: Set(None),
            merge_strategy: Set(None),
            merge_commit_sha: Set(None),
            base_sha: Set(None),
            head_repo_id: Set(None),
            head_is_external: Set(false),
            ci_approved_sha: Set(None),
            ci_approved_by: Set(None),
            ci_approved_at: Set(None),
            milestone_id: Set(Some(ms_ids[0])),
            labels: Set(None),
            created_at: Set(created_at),
            updated_at: Set(created_at),
            closed_at: Set(None),
            merged_at: Set(None),
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
            closing_issues: NotSet,
        }
        .insert(&db)
        .await
        .expect("insert pr");
        pr_num += 1;
    }

    // Background noise across other milestones and unmilestoned rows.
    for bg in 0..background_rows {
        let ms = if bg % 5 == 0 {
            Some(ms_ids[(bg as usize % 4) + 1])
        } else {
            None
        };
        let state = if bg % 3 == 0 { "closed" } else { "open" };
        let created_at = now + chrono::Duration::seconds(issue_num);
        issue::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            number: Set(issue_num),
            title: Set(format!("bg issue {bg}")),
            body: Set(None),
            state: Set(state.to_string()),
            author_id: Set(owner.id),
            assignee_id: Set(None),
            milestone_id: Set(ms),
            created_at: Set(created_at),
            updated_at: Set(created_at),
            closed_at: Set(None),
            deleted_at: Set(None),
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
            closed_by_pull_id: NotSet,
        }
        .insert(&db)
        .await
        .expect("insert bg issue");
        issue_num += 1;

        let pr_state = if bg % 3 == 0 { "merged" } else { "open" };
        let pr_at = now + chrono::Duration::seconds(pr_num);
        pull_request::ActiveModel {
            id: NotSet,
            repo_id: Set(repo.id),
            number: Set(pr_num),
            title: Set(format!("bg pr {bg}")),
            body: Set(None),
            state: Set(pr_state.to_string()),
            is_draft: Set(false),
            auto_merge_enabled: Set(false),
            auto_merge_strategy: Set(None),
            auto_merge_enabled_by_id: Set(None),
            auto_merge_enabled_at: Set(None),
            author_id: Set(owner.id),
            reviewer_id: Set(None),
            head_branch: Set(format!("bg-{pr_num}")),
            base_branch: Set("main".to_string()),
            head_sha: Set(None),
            merge_strategy: Set(None),
            merge_commit_sha: Set(None),
            base_sha: Set(None),
            head_repo_id: Set(None),
            head_is_external: Set(false),
            ci_approved_sha: Set(None),
            ci_approved_by: Set(None),
            ci_approved_at: Set(None),
            milestone_id: Set(ms),
            labels: Set(None),
            created_at: Set(pr_at),
            updated_at: Set(pr_at),
            closed_at: Set(None),
            merged_at: Set(None),
            original_author: NotSet,
            original_author_id: NotSet,
            original_service: NotSet,
            closing_issues: NotSet,
        }
        .insert(&db)
        .await
        .expect("insert bg pr");
        pr_num += 1;
    }

    // Foreign item in other_repo.
    issue::ActiveModel {
        id: NotSet,
        repo_id: Set(other_repo.id),
        number: Set(1),
        title: Set("foreign".to_string()),
        body: Set(None),
        state: Set("open".to_string()),
        author_id: Set(owner.id),
        assignee_id: Set(None),
        milestone_id: Set(Some(foreign_ms.id)),
        created_at: Set(now),
        updated_at: Set(now),
        closed_at: Set(None),
        deleted_at: Set(None),
        original_author: NotSet,
        original_author_id: NotSet,
        original_service: NotSet,
        closed_by_pull_id: NotSet,
    }
    .insert(&db)
    .await
    .expect("insert foreign issue");

    // 1. Verify single SQL statement for all 5 milestones.
    let statements: Arc<Mutex<Vec<Statement>>> = Arc::default();
    let sink = Arc::clone(&statements);
    db.set_metric_callback(move |info| sink.lock().unwrap().push(info.statement.clone()));

    let counts = milestone_ops::counts_by_milestone_ids(&db, repo.id, &ms_ids)
        .await
        .expect("count milestones");
    let executed = std::mem::take(&mut *statements.lock().unwrap());
    assert_eq!(
        executed.len(),
        1,
        "counts_by_milestone_ids must run in ONE query, ran {}: {executed:#?}",
        executed.len()
    );
    assert_eq!(
        counts.get(&ms_ids[0]).copied(),
        Some(milestone_ops::MilestoneCounts {
            open_issues: 7,
            closed_issues: 5,
        })
    );
    assert!(
        !counts.contains_key(&foreign_ms.id),
        "foreign milestone not counted"
    );

    // 2. Verify filtered paginated queries and totals on this backend.
    let (open_issues_page, open_issues_total) =
        issue_ops::list_by_repo_paginated(&db, repo.id, Some("open"), Some(ms_ids[0]), 0, 2)
            .await
            .expect("list issues by milestone");
    assert_eq!(open_issues_total, 4);
    assert_eq!(open_issues_page.len(), 2);

    let (labelled_ids, labelled_total) = issue_label_ops::find_issues_with_all_labels(
        &db,
        repo.id,
        &[bug_label.id],
        Some("open"),
        Some(ms_ids[0]),
        0,
        2,
    )
    .await
    .expect("list labelled issues by milestone");
    assert_eq!(labelled_total, 3);
    assert_eq!(labelled_ids.len(), 2);

    let (open_prs_page, open_prs_total) =
        pull_request_ops::list_by_repo_paginated(&db, repo.id, Some("open"), Some(ms_ids[0]), 0, 1)
            .await
            .expect("list prs by milestone");
    assert_eq!(open_prs_total, 2);
    assert_eq!(open_prs_page.len(), 1);

    // Foreign milestone yields empty page + 0 total.
    let (foreign_issues, foreign_total) =
        issue_ops::list_by_repo_paginated(&db, repo.id, None, Some(foreign_ms.id), 0, 20)
            .await
            .expect("foreign milestone filter");
    assert_eq!(foreign_total, 0);
    assert!(foreign_issues.is_empty());

    // 3. Refresh statistics and inspect query plans of the exact statements sent.
    match backend {
        DatabaseBackend::Postgres => {
            db.execute_unprepared("ANALYZE issues; ANALYZE pull_requests;")
                .await
                .expect("analyze pg");
        }
        DatabaseBackend::MySql => {
            db.execute_unprepared("ANALYZE TABLE issues, pull_requests;")
                .await
                .expect("analyze mysql");
        }
        DatabaseBackend::Sqlite => {
            db.execute_unprepared("ANALYZE;")
                .await
                .expect("analyze sqlite");
        }
    }

    statements.lock().unwrap().clear();
    let _ = issue_ops::list_by_repo_paginated(&db, repo.id, Some("open"), Some(ms_ids[0]), 0, 20)
        .await
        .expect("capture issue statements");
    let issue_stmts = std::mem::take(&mut *statements.lock().unwrap());

    let _ = pull_request_ops::list_by_repo_paginated(
        &db,
        repo.id,
        Some("open"),
        Some(ms_ids[0]),
        0,
        20,
    )
    .await
    .expect("capture pr statements");
    let pr_stmts = std::mem::take(&mut *statements.lock().unwrap());

    let counts_stmt = milestone_ops::counts_statement(backend, repo.id, &ms_ids);

    eprintln!("=== BACKEND: {backend:?} ===");
    for (idx, stmt) in issue_stmts.into_iter().enumerate() {
        let plan = explain_lines(&db, stmt).await;
        eprintln!(
            "-- issues list by milestone [{idx}] --\n{}",
            plan.join("\n")
        );
    }
    for (idx, stmt) in pr_stmts.into_iter().enumerate() {
        let plan = explain_lines(&db, stmt).await;
        eprintln!("-- prs list by milestone [{idx}] --\n{}", plan.join("\n"));
    }
    let counts_plan = explain_lines(&db, counts_stmt).await;
    eprintln!("-- milestone counts --\n{}", counts_plan.join("\n"));
}
