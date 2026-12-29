//! Every push gets its pipeline on a server database, although that refuses the
//! transaction of one of two writers that wait for each other (card_8fc4e27cb372).
//! SQLite refuses otherwise, and is covered beside the engine.

use std::sync::Arc;
use std::time::Duration;

use rg_db::entities::pipeline;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, QueryFilter, QueryOrder,
};

use crate::common::{
    build_test_app_state_with, create_repo, register_full, wait_for_listener, StateOverrides,
    SHARED_SERVER_DB,
};

const CONFIG: &str =
    "concurrency:\n  group: deploy\n  cancel_in_progress: true\nbuild:\n  script: [echo one]\n";

/// Refuse the first job written for `repo_id` as the victim of a deadlock is. By
/// then the pipeline and its stage are written, and the one before is canceled.
async fn refuse_once(db: &rg_db::DatabaseConnection, repo_id: i64) {
    let statements = match db.get_database_backend() {
        // A sequence counts on when the transaction is rolled back.
        DatabaseBackend::Postgres => vec![
            "CREATE SEQUENCE injected_refusals".to_string(),
            format!(
                "CREATE FUNCTION refuse_once() RETURNS trigger AS $$ BEGIN \
                 IF NEW.repo_id = {repo_id} AND nextval('injected_refusals') = 1 THEN \
                 RAISE EXCEPTION 'injected' USING ERRCODE = '40P01'; END IF; \
                 RETURN NEW; END $$ LANGUAGE plpgsql"
            ),
            "CREATE TRIGGER refuse_once BEFORE INSERT ON pipeline_jobs \
             FOR EACH ROW EXECUTE FUNCTION refuse_once()"
                .to_string(),
        ],
        // So does a table that knows no transactions.
        _ => vec![
            "CREATE TABLE injected_refusals (n INT) ENGINE = MyISAM".to_string(),
            format!(
                "CREATE TRIGGER refuse_once BEFORE INSERT ON pipeline_jobs FOR EACH ROW BEGIN \
                 IF NEW.repo_id = {repo_id} THEN INSERT INTO injected_refusals VALUES (1); \
                 IF (SELECT COUNT(*) FROM injected_refusals) = 1 THEN \
                 SIGNAL SQLSTATE '40001' SET MYSQL_ERRNO = 1213, MESSAGE_TEXT = 'injected'; \
                 END IF; END IF; END"
            ),
        ],
    };
    for statement in statements {
        db.execute_unprepared(&statement).await.unwrap();
    }
}

/// Take the injection away, and say how many jobs it has seen.
async fn stop_refusing(db: &rg_db::DatabaseConnection) -> i64 {
    let (seen, cleanup) = match db.get_database_backend() {
        DatabaseBackend::Postgres => (
            "SELECT last_value FROM injected_refusals",
            [
                "DROP FUNCTION refuse_once CASCADE",
                "DROP SEQUENCE injected_refusals",
            ],
        ),
        _ => (
            "SELECT COUNT(*) FROM injected_refusals",
            ["DROP TRIGGER refuse_once", "DROP TABLE injected_refusals"],
        ),
    };
    let seen = sea_orm::Statement::from_string(db.get_database_backend(), seen);
    let seen = db.query_one_raw(seen).await.unwrap().unwrap();
    for statement in cleanup {
        db.execute_unprepared(statement).await.unwrap();
    }
    seen.try_get_by_index(0).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PLOMBIR_GIT_TEST_DATABASE_URL pointing at disposable PostgreSQL or MySQL"]
async fn server_database_every_push_gets_one_pipeline() {
    let _shared = SHARED_SERVER_DB.lock().await;
    let url = std::env::var("PLOMBIR_GIT_TEST_DATABASE_URL")
        .expect("PLOMBIR_GIT_TEST_DATABASE_URL must name a disposable database");
    let db = rg_db::connect_with_pool(&url, rg_db::TEST_CONNECT_TIMEOUT_SECS, 60, 10)
        .await
        .expect("connect to disposable database");
    rg_db::run_migrations(&db).await.expect("migrate database");
    let dir = tempfile::tempdir().unwrap();
    let repo_root = dir.path().join("repos");
    std::fs::create_dir_all(&repo_root).unwrap();
    let mut state = build_test_app_state_with(
        db.clone(),
        repo_root,
        StateOverrides {
            ci_engine: Some(Arc::new(rg_ci::CiEngine::new())),
            ..Default::default()
        },
    );
    state.external_runners = true;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let app = rg_http::create_router_for_test(state);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    wait_for_listener(&address).await;
    let base = format!("http://{address}");
    let owner = format!("push{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let (token, _) = register_full(&base, &owner, &format!("{owner}@example.com")).await;
    let repo_id = create_repo(&base, &token, "ci").await;
    let commit = |branch: String, path: String, content: &'static str| {
        let request = reqwest::Client::new()
            .post(format!("{base}/api/v1/repos/{owner}/ci/contents/{path}"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "branch": branch, "content": content, "message": path }));
        async move {
            let answered = request.send().await.unwrap();
            assert!(answered.status().is_success(), "{answered:?}");
        }
    };
    let pipelines = |count: usize| {
        let db = db.clone();
        async move {
            let mut statuses = Vec::new();
            for _ in 0..1500 {
                statuses = pipeline::Entity::find()
                    .filter(pipeline::Column::RepoId.eq(repo_id))
                    .order_by_asc(pipeline::Column::Id)
                    .all(&db)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|pipeline| pipeline.status)
                    .collect::<Vec<_>>();
                if statuses.len() >= count {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(statuses.len(), count, "{statuses:?}");
            statuses
        }
    };

    commit("main".into(), ".plombir-git-ci.yml".into(), CONFIG).await;
    assert_eq!(pipelines(1).await, ["pending"]);

    refuse_once(&db, repo_id).await;
    commit("main".into(), "README.md".into(), "again\n").await;
    let refused = tokio::spawn(pipelines(2)).await;
    assert_eq!(stop_refusing(&db).await, 2, "the refused job came again");
    assert_eq!(refused.unwrap(), ["canceled", "pending"]);

    // Pushes to several branches share the group, and come at once.
    const BRANCHES: usize = 6;
    for branch in 0..BRANCHES {
        let created = reqwest::Client::new()
            .post(format!("{base}/api/v1/repos/{owner}/ci/branches"))
            .bearer_auth(&token)
            .json(&serde_json::json!({ "name": format!("b{branch}"), "from": "main" }))
            .send()
            .await
            .unwrap();
        assert!(created.status().is_success(), "{created:?}");
    }
    // A new branch is a push of its own.
    let mut there = pipelines(2 + BRANCHES).await.len();
    for round in 0..5 {
        let pushes = (0..BRANCHES)
            .map(|branch| {
                tokio::spawn(commit(format!("b{branch}"), format!("{round}.md"), "one\n"))
            })
            .collect::<Vec<_>>();
        for push in pushes {
            push.await.unwrap();
        }
        there += BRANCHES;
        let statuses = pipelines(there).await;
        let pending = statuses
            .iter()
            .filter(|status| *status == "pending")
            .count();
        assert_eq!(pending, 1, "{statuses:?}");
    }
    server.abort();
}
